//! `try`: one builder Launch for one task, end to end (S1-10).
//!
//! ```text
//! begin Attempt (task must be active) ─> runtime plan ─> prepare (probe,
//! manifest, clone, token, broker socket) ─> prompt/key files ─> spawn
//! PTY output ─> terminal text ─> ExcerptSanitizer ─> excerpts (class 2)
//!            └─> raw record (class 3, opt-in; else a gap marker)
//! exit ─> reaped ─> ReportConsumed ─> key file removed (also on error)
//!      ─> each applied submission: Change PrCreated
//!      ─> capsules sealed: the Launch, then each submission's intents
//! ```
//!
//! The Attempt's state is never stored; `crate::status` derives it.

use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use tomte_core::evidence::ReviewRole;

use std::path::PathBuf;

use tomte_core::ids::{AttemptId, Generation, LaunchId};
use tomte_core::record::{ExcerptSanitizer, RawKind, Redacted};

use crate::attach::{TAP_QUEUE, TapItem, TapReceiver, output_tap};
use crate::claude::{self, ClaudeRuntime};
use crate::control::{TryMessage, TryOutcome};
use crate::daemon::{Daemon, log};
use crate::engine::TaskView;
use crate::error::{Error, Result, io_at};
use crate::manifest::ResourceLimits;
use crate::store::state_label;
use crate::supervisor::LaunchSpec;
use crate::supervisor::RunningLaunch;

/// How long output may still drain after the Launch settled.
const DRAIN: Duration = Duration::from_secs(5);

impl Daemon {
    /// Runs one builder Launch for `task` and reports through `send` as it
    /// goes; returns once the Launch is settled and its capsules sealed.
    pub fn try_task(&self, task: &str, send: &mut dyn FnMut(TryMessage)) -> Result<TryOutcome> {
        let runtime = self.runtime.clone().ok_or_else(|| {
            Error::Invalid("no agent runtime configured; run `tomte init`".into())
        })?;
        let task = task.to_owned();
        let lanes = self.draft_ci.is_some() && runtime.pi().is_some();
        let (attempt, view) = self.ask(move |e| {
            let pair = e.begin_attempt(&task)?;
            if lanes {
                e.store.set_attempt_budget(
                    &pair.0,
                    crate::scheduler::launch_limit(pair.1.spec.policy.review_seats),
                    crate::scheduler::REWORK_LIMIT,
                    crate::ids::now_ms(),
                )?;
            }
            Ok(pair)
        })?;
        self.run_builder(&runtime, attempt, view, send)
    }

    pub(crate) fn run_builder(
        &self,
        runtime: &crate::config::RuntimeSettings,
        attempt: AttemptId,
        view: TaskView,
        send: &mut dyn FnMut(TryMessage),
    ) -> Result<TryOutcome> {
        let launch = crate::ids::new_launch_id()?;
        let mut credential = None;
        let started = self.start_launch(runtime, &attempt, &view, &launch, &mut credential, send);
        let (running, taps) = match started {
            Ok(started) => started,
            Err(err) => {
                if matches!(err, Error::Admission(_)) {
                    let id = attempt.clone();
                    if self.ask(move |e| e.store.shift_member(&id))? {
                        return Err(err);
                    }
                }
                let (id, why) = (attempt.clone(), err.to_string());
                if let Err(mark) = self.ask(move |e| e.mark_setup_failed(&id, &why)) {
                    log(&format!("{attempt}: {mark}"));
                }
                return Err(err);
            }
        };
        let (done, finished) = mpsc::channel();
        thread::spawn(move || {
            let _ = done.send(running.wait());
        });
        let mut recorder = Recorder::new(self, &launch);
        let mut ended = None;
        let mut drain_deadline = None;
        let mut closed = false;
        loop {
            match taps.items.recv_timeout(Duration::from_millis(100)) {
                Ok(item) => recorder.items(coalesce(item, &taps.items), send),
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    closed = true;
                    break;
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            if ended.is_none()
                && let Ok(result) = finished.try_recv()
            {
                ended = Some(result);
                drain_deadline = Some(Instant::now() + DRAIN);
            }
            if drain_deadline.is_some_and(|d| Instant::now() >= d) {
                break;
            }
        }
        if closed {
            // The PTY closed: what the tap held or dropped after its last
            // queued item.
            recorder.items(taps.take_tail(), send);
        } else {
            // The drain deadline passed with the PTY still open (a process
            // outside the reaped scope holds it): output still queued, or
            // held back by the tap, is not recorded, only counted as a gap.
            let backlog = taps.backlog();
            let unrecorded = taps
                .items
                .try_iter()
                .map(|item| match item {
                    TapItem::Chunk(chunk) => u64::try_from(chunk.len()).unwrap_or(u64::MAX),
                    TapItem::Dropped(n) => n,
                })
                .fold(backlog, u64::saturating_add);
            if unrecorded > 0 {
                recorder.items(vec![TapItem::Dropped(unrecorded)], send);
            }
        }
        drop(taps);
        recorder.finish(send);
        let outcome = match ended {
            Some(result) => result,
            None => finished
                .recv()
                .map_err(|_| Error::Invalid("launch waiter vanished".into()))?,
        }
        .map_err(launch_error)?;
        // The key is the agent's credential, not Tomte's record: it does not
        // outlive the Launch.
        drop(credential);
        let state = self.sup.report_consumed(&launch).map_err(launch_error)?;
        if let Some(broker) = &self.broker
            && let Err(err) = broker.track_changes(Some(&launch))
        {
            log(&format!("{launch}: change: {err}"));
        }
        let id = launch.clone();
        let capsules = self.ask(move |e| e.seal_launch(&id))?;
        Ok(TryOutcome {
            task_id: view.spec.task_id,
            attempt: attempt.to_string(),
            launch: launch.to_string(),
            launch_state: state_label(state),
            exit_code: outcome.exit_code,
            capsules,
        })
    }

    /// Plans, prepares and spawns the Launch. The runtime credential, if
    /// any, is owned by `credential` from the moment it is written.
    fn start_launch(
        &self,
        runtime: &crate::config::RuntimeSettings,
        attempt: &AttemptId,
        view: &TaskView,
        launch: &LaunchId,
        credential: &mut Option<Credential>,
        send: &mut dyn FnMut(TryMessage),
    ) -> Result<(RunningLaunch, TapReceiver)> {
        let generation = Generation(1);
        let prepare = |command, extras, brief: &str| {
            let prepared = self
                .sup
                .prepare(LaunchSpec {
                    launch: launch.clone(),
                    attempt: attempt.clone(),
                    generation,
                    source_repo: self.repo.clone(),
                    command,
                    limits: ResourceLimits::default(),
                    extras,
                })
                .map_err(launch_error)?;
            self.stage_brief(prepared, attempt, generation, brief)
        };
        let prepared = match runtime {
            crate::config::RuntimeSettings::Claude {
                claude_bin,
                model,
                api_key_file,
            } => {
                let plan = ClaudeRuntime {
                    binary: claude_bin.clone(),
                    model: model.clone(),
                    api_key_file: api_key_file.clone(),
                }
                .plan(&view.spec, launch, generation)?;
                let prepared = prepare(plan.command, plan.extras, &plan.brief)?;
                for (name, contents) in plan.files {
                    let path = prepared.manifest().dirs().sock.join(name);
                    if name == claude::API_KEY_FILE {
                        *credential = Some(Credential::Claude(path.clone()));
                    }
                    write_private(&path, &contents)?;
                }
                prepared
            }
            crate::config::RuntimeSettings::Pi { .. } => {
                let (prepared, guard) = self.prepare_pi(
                    attempt,
                    launch,
                    generation,
                    ReviewRole::Builder,
                    &claude::prompt(&view.spec),
                )?;
                *credential = Some(Credential::Pi { _dir: guard });
                prepared
            }
        }
        .with_resources([tomte_core::schedule::Resource::Heavy]);
        let (tap, taps) = output_tap(TAP_QUEUE);
        let running = prepared.with_output(tap).spawn().map_err(launch_error)?;
        send(TryMessage::Started {
            launch: launch.to_string(),
            scope_unit: running.scope_unit().to_owned(),
        });
        Ok((running, taps))
    }

    fn stage_brief(
        &self,
        p: crate::supervisor::PreparedLaunch,
        attempt: &AttemptId,
        generation: Generation,
        brief: &str,
    ) -> Result<crate::supervisor::PreparedLaunch> {
        let attempt = attempt.clone();
        let original = brief.to_owned();
        let launch = p.launch().id().clone();
        let text = self.ask(move |e| {
            e.store
                .steering_brief(&attempt, generation.0, &launch, original)
        })?;
        match text {
            Some(steered) => p.stage_steered_brief(steered.as_bytes()),
            None => p.stage_artifacts(brief.as_bytes()),
        }
        .map_err(launch_error)
    }
    pub(crate) fn prepare_pi(
        &self,
        attempt: &AttemptId,
        launch: &LaunchId,
        generation: Generation,
        role: ReviewRole,
        brief: &str,
    ) -> Result<(crate::supervisor::PreparedLaunch, crate::pi::AgentDir)> {
        let pi = self
            .runtime
            .as_ref()
            .and_then(crate::config::RuntimeSettings::pi)
            .ok_or_else(|| Error::Admission("no Pi runtime configured".into()))?;
        // A second copy under a mounted system root or in the clone would
        // bypass the agent-directory boundary regardless of file mode.
        let source = fs::canonicalize(&self.repo).map_err(io_at(&self.repo))?;
        let auth = fs::canonicalize(&pi.auth_file).map_err(io_at(&pi.auth_file))?;
        if auth.starts_with(source)
            || ["/usr", "/etc", "/bin", "/sbin", "/lib", "/lib64"]
                .iter()
                .any(|root| auth.starts_with(root))
        {
            return Err(Error::Admission(
                "Pi credentials must be outside the repository and sandbox system mounts".into(),
            ));
        }
        let plan = pi.plan(launch, generation, role)?;
        let p = self
            .sup
            .prepare(LaunchSpec {
                launch: launch.clone(),
                attempt: attempt.clone(),
                generation,
                source_repo: self.repo.clone(),
                command: plan.command.clone(),
                limits: ResourceLimits::default(),
                extras: plan.extras.clone(),
            })
            .map_err(launch_error)?;
        let p = self.stage_brief(p, attempt, generation, brief)?;
        let credential = plan.stage(p.manifest().dirs())?;
        Ok((p, credential))
    }

    /// Runs an independent reviewer in a fresh clone. The returned diagnostic
    /// is scoped to the allocated Launch, not evidence that a candidate passed.
    /// The evidence compiler separately requires a matching assignment and refs.
    pub fn review(
        &self,
        attempt: &AttemptId,
        generation: Generation,
        brief: &str,
    ) -> Result<(tomte_core::schedule::ScopeId, crate::pi::ReviewReport)> {
        use tomte_core::launch::{ExitRecord, LaunchState};
        let launch = crate::ids::new_launch_id()?;
        let brief = format!("{brief}\n\n{}", crate::pi::REPORT_INSTRUCTIONS);
        let (p, _credential) =
            self.prepare_pi(attempt, &launch, generation, ReviewRole::Reviewer, &brief)?;
        let path = p
            .manifest()
            .dirs()
            .sock
            .join(crate::artifacts::ArtifactNames::new(&launch, generation).report);
        let outcome = p
            .with_resources([tomte_core::schedule::Resource::Heavy])
            .spawn()
            .and_then(RunningLaunch::wait)
            .map_err(launch_error)?;
        if outcome.launch.state() != LaunchState::ExitedReportPending(ExitRecord::Exited(0)) {
            self.sup
                .report_finished(&launch, false)
                .map_err(launch_error)?;
            return Err(Error::Invalid(format!(
                "review {launch} ended in {:?}",
                outcome.launch.state()
            )));
        }
        let report = read_report(&path);
        self.sup
            .report_finished(&launch, report.as_ref().is_ok_and(|r| r.defect.is_none()))
            .map_err(launch_error)?;
        Ok((
            tomte_core::schedule::ScopeId { launch, generation },
            report?,
        ))
    }
}

pub(crate) fn read_report(path: &std::path::Path) -> Result<crate::pi::ReviewReport> {
    let mut bytes = Vec::new();
    OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(path)
        .and_then(|f| {
            if !f.metadata()?.is_file() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "report is not a regular file",
                ));
            }
            f.take(crate::pi::MAX_REPORT_BYTES as u64 + 1)
                .read_to_end(&mut bytes)
        })
        .map_err(io_at(path))?;
    Ok(crate::pi::parse_report(&bytes))
}

#[cfg(test)]
mod report_tests {
    #[test]
    fn report_rejects_links_and_fifos_without_waiting_for_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("regular");
        std::fs::write(&target, "agent data").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(target, &link).unwrap();
        assert!(super::read_report(&link).is_err());
        let fifo = dir.path().join("fifo");
        rustix::fs::mkfifoat(rustix::fs::CWD, &fifo, rustix::fs::Mode::RUSR).unwrap();
        assert!(super::read_report(&fifo).is_err());
    }
}

/// A runtime credential file, removed when dropped: when the Launch ends,
/// and on every error or unwinding path before that. A crash is covered by
/// the sweep at daemon start.
enum Credential {
    Claude(PathBuf),
    Pi { _dir: crate::pi::AgentDir },
}

impl Drop for Credential {
    fn drop(&mut self) {
        let Self::Claude(path) = self else {
            return;
        };
        match fs::remove_file(&*path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => log(&format!("removing {}: {err}", path.display())),
        }
    }
}

pub(crate) fn launch_error(err: crate::supervisor::LaunchError) -> Error {
    match err {
        crate::supervisor::LaunchError::Unregistered(reason) => Error::Admission(reason),
        other => Error::Invalid(format!("launch: {other}")),
    }
}

fn write_private(path: &std::path::Path, contents: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(io_at(path))?;
    file.write_all(contents).map_err(io_at(path))
}

/// Turns PTY chunks into recorded excerpts and raw records.
struct Recorder<'a> {
    daemon: &'a Daemon,
    launch: LaunchId,
    utf8: Vec<u8>,
    text: TermText,
    sanitizer: ExcerptSanitizer,
}

impl<'a> Recorder<'a> {
    fn new(daemon: &'a Daemon, launch: &LaunchId) -> Self {
        Self {
            daemon,
            launch: launch.clone(),
            utf8: Vec::new(),
            text: TermText::default(),
            sanitizer: ExcerptSanitizer::new(),
        }
    }

    fn items(&mut self, items: Vec<TapItem>, send: &mut dyn FnMut(TryMessage)) {
        for item in items {
            match item {
                TapItem::Chunk(chunk) => self.chunk(&chunk, send),
                TapItem::Dropped(bytes) => self.dropped(bytes, send),
            }
        }
    }

    /// Output the bounded tap could not take: the text around the hole is
    /// flushed, so nothing is stitched across it, and a `backpressure` gap
    /// is recorded in its place.
    fn dropped(&mut self, bytes: u64, send: &mut dyn FnMut(TryMessage)) {
        let rest = String::from_utf8_lossy(&std::mem::take(&mut self.utf8)).into_owned();
        let plain = self.text.feed(&rest);
        self.text = TermText::default();
        let redacted = self.sanitizer.push(&plain);
        self.excerpt(redacted, send);
        let tail = std::mem::take(&mut self.sanitizer).finish();
        self.excerpt(tail, send);
        let (id, len) = (
            self.launch.clone(),
            usize::try_from(bytes).unwrap_or(usize::MAX),
        );
        if let Err(err) = self.daemon.ask(move |e| e.record_backpressure(&id, len)) {
            log(&format!("{}: gap: {err}", self.launch));
        }
    }

    fn chunk(&mut self, chunk: &[u8], send: &mut dyn FnMut(TryMessage)) {
        let (id, data) = (self.launch.clone(), chunk.to_vec());
        if let Err(err) = self
            .daemon
            .ask(move |e| e.record_raw(&id, RawKind::Pty, &data))
        {
            log(&format!("{}: raw record: {err}", self.launch));
        }
        self.utf8.extend_from_slice(chunk);
        let decoded = take_text(&mut self.utf8);
        let plain = self.text.feed(&decoded);
        let redacted = self.sanitizer.push(&plain);
        self.excerpt(redacted, send);
    }

    fn finish(mut self, send: &mut dyn FnMut(TryMessage)) {
        let rest = String::from_utf8_lossy(&self.utf8).into_owned();
        let plain = self.text.feed(&rest);
        let redacted = self.sanitizer.push(&plain);
        self.excerpt(redacted, send);
        let tail = std::mem::take(&mut self.sanitizer).finish();
        self.excerpt(tail, send);
    }

    fn excerpt(&self, redacted: Redacted, send: &mut dyn FnMut(TryMessage)) {
        if redacted.text().is_empty() {
            return;
        }
        // Recorded first: what a slow client does never holds the record.
        let (id, text) = (self.launch.clone(), redacted.text().to_owned());
        if let Err(err) = self.daemon.ask(move |e| e.record_redacted(&id, &redacted)) {
            log(&format!("{}: excerpt: {err}", self.launch));
        }
        send(TryMessage::Excerpt(text));
    }
}

/// Most bytes [`coalesce`] joins into one chunk.
const COALESCE_BYTES: usize = 64 * 1024;

/// `first` and the chunks queued right behind it, joined up to
/// [`COALESCE_BYTES`], so a burst of small PTY reads costs a few store
/// writes instead of one each. Stops after a drop marker.
fn coalesce(first: TapItem, items: &mpsc::Receiver<TapItem>) -> Vec<TapItem> {
    let TapItem::Chunk(mut joined) = first else {
        return vec![first];
    };
    while joined.len() < COALESCE_BYTES {
        match items.try_recv() {
            Ok(TapItem::Chunk(next)) => joined.extend_from_slice(&next),
            Ok(marker @ TapItem::Dropped(_)) => return vec![TapItem::Chunk(joined), marker],
            Err(_) => break,
        }
    }
    vec![TapItem::Chunk(joined)]
}

/// Decodes the complete UTF-8 prefix of `buf`, keeping an incomplete
/// trailing sequence for the next chunk.
fn take_text(buf: &mut Vec<u8>) -> String {
    match std::str::from_utf8(buf) {
        Ok(text) => {
            let text = text.to_owned();
            buf.clear();
            text
        }
        Err(err) if err.error_len().is_none() => {
            let tail = buf.split_off(err.valid_up_to());
            let text = String::from_utf8_lossy(buf).into_owned();
            *buf = tail;
            text
        }
        Err(_) => {
            let text = String::from_utf8_lossy(buf).into_owned();
            buf.clear();
            text
        }
    }
}

/// Where [`TermText`] is inside a terminal escape sequence.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum Escape {
    /// Plain text.
    #[default]
    Text,
    /// After `ESC`.
    Esc,
    /// Inside `ESC [ ...` until a final byte `@`..`~`.
    Csi,
    /// Inside `ESC ] ...` until `BEL` or `ESC \`.
    Osc,
    /// After `ESC` inside an OSC string.
    OscEsc,
}

/// Strips terminal escape sequences and control characters other than
/// newline and tab from PTY text, across chunk boundaries, so excerpts are
/// text (ADR-0001 §5).
#[derive(Debug, Default)]
pub(crate) struct TermText {
    state: Escape,
}

impl TermText {
    pub(crate) fn feed(&mut self, text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        for c in text.chars() {
            self.state = match (self.state, c) {
                (Escape::Text, '\u{1b}') => Escape::Esc,
                (Escape::Text, c) => {
                    if !c.is_control() || c == '\n' || c == '\t' {
                        out.push(c);
                    }
                    Escape::Text
                }
                (Escape::Esc, '[') => Escape::Csi,
                (Escape::Esc, ']') => Escape::Osc,
                (Escape::Esc, _) => Escape::Text,
                (Escape::Csi, c) if ('@'..='~').contains(&c) => Escape::Text,
                (Escape::Csi, _) => Escape::Csi,
                (Escape::Osc, '\u{7}') => Escape::Text,
                (Escape::Osc, '\u{1b}') => Escape::OscEsc,
                (Escape::Osc, _) => Escape::Osc,
                (Escape::OscEsc, '\\') => Escape::Text,
                (Escape::OscEsc, _) => Escape::Osc,
            };
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Catches escape sequences (colors, titles, cursor moves) or carriage
    /// returns reaching excerpts, including a sequence split across chunks.
    #[test]
    fn terminal_text_drops_escapes_across_chunks() {
        let mut t = TermText::default();
        let mut out = t.feed("\u{1b}[1;3");
        out.push_str(&t.feed("2mred\u{1b}[0m\r\n\u{1b}]0;title\u{7}ok\tdone\u{1b}]8;;x\u{1b}\\!"));
        assert_eq!(out, "red\nok\tdone!");
    }

    /// Catches a multibyte character split across PTY reads turning into
    /// replacement characters.
    #[test]
    fn utf8_split_across_chunks_is_kept() {
        let bytes = "né".as_bytes();
        let mut buf = bytes[..2].to_vec();
        let first = take_text(&mut buf);
        buf.extend_from_slice(&bytes[2..]);
        assert_eq!(format!("{first}{}", take_text(&mut buf)), "né");
    }
}
