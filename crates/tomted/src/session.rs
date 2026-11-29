//! `try`: one builder Launch for one task, end to end (S1-10).
//!
//! ```text
//! begin Attempt (task must be active) ─> runtime plan ─> prepare (probe,
//! manifest, clone, token, broker socket) ─> prompt/key files ─> spawn
//! PTY output ─> terminal text ─> ExcerptSanitizer ─> excerpts (class 2)
//!            └─> raw record (class 3, opt-in; else a gap marker)
//! exit ─> reaped ─> ReportConsumed ─> key file removed
//!      ─> each applied submission: Change PrCreated
//!      ─> capsules sealed: the Launch, then each submission's intents
//! ```
//!
//! The Attempt's state is never stored; `crate::status` derives it.

use std::fs::{self, OpenOptions, Permissions};
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use tomte_core::change::ChangeEvent;
use tomte_core::ids::{Generation, LaunchId, OpId};
use tomte_core::record::{ExcerptSanitizer, RawKind, Redacted};

use crate::capsule::Subject;
use crate::claude;
use crate::control::{TryMessage, TryOutcome};
use crate::daemon::{Daemon, log};
use crate::error::{Error, Result, io_at};
use crate::manifest::ResourceLimits;
use crate::store::state_label;
use crate::supervisor::LaunchSpec;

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
        let (attempt, view) = self.ask(move |e| e.begin_attempt(&task))?;
        let launch = crate::ids::new_launch_id()?;
        let plan = runtime.plan(&view.spec, &launch)?;
        let spec = LaunchSpec {
            launch: launch.clone(),
            attempt: attempt.clone(),
            generation: Generation(1),
            source_repo: self.repo.clone(),
            command: plan.command,
            limits: ResourceLimits::default(),
            extras: plan.extras,
        };
        let prepared = self.sup.prepare(spec).map_err(launch_error)?;
        let sock = prepared.manifest().dirs().sock.clone();
        for (name, contents) in &plan.files {
            write_private(&sock.join(name), contents)?;
        }
        let (output, chunks) = mpsc::channel();
        let running = prepared.with_output(output).spawn().map_err(launch_error)?;
        send(TryMessage::Started {
            launch: launch.to_string(),
            scope_unit: running.scope_unit().to_owned(),
        });
        let (done, finished) = mpsc::channel();
        thread::spawn(move || {
            let _ = done.send(running.wait());
        });
        let mut recorder = Recorder::new(self, &launch);
        let mut ended = None;
        let mut drain_deadline = None;
        loop {
            match chunks.recv_timeout(Duration::from_millis(100)) {
                Ok(chunk) => recorder.chunk(&chunk, send),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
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
        let _ = fs::remove_file(sock.join(claude::API_KEY_FILE));
        let state = self.sup.report_consumed(&launch).map_err(launch_error)?;
        self.record_changes(&launch);
        let capsules = self.seal(&launch)?;
        Ok(TryOutcome {
            task_id: view.spec.task_id,
            attempt: attempt.to_string(),
            launch: launch.to_string(),
            launch_state: state_label(state),
            exit_code: outcome.exit_code,
            capsules,
        })
    }

    /// Records `PrCreated` on the Change of each of `launch`'s submissions
    /// whose push and PR are both applied, unless already recorded. A
    /// submission that is not settled keeps no Change yet.
    fn record_changes(&self, launch: &LaunchId) {
        let Some(broker) = &self.broker else { return };
        let id = launch.clone();
        let submissions = match self.ask(move |e| e.submissions(&id)) {
            Ok(s) => s,
            Err(err) => {
                log(&format!("{launch}: submissions: {err}"));
                return;
            }
        };
        for submission in submissions {
            let push = submission.push_op.clone();
            let Ok(evaluated) = broker.candidate_evaluated(&push) else {
                continue;
            };
            let recorded = self.ask(move |e| {
                if e.store().change(&push)?.is_some() {
                    return Ok(());
                }
                e.record_change(&push, &ChangeEvent::PrCreated(evaluated))
                    .map(drop)
            });
            if let Err(err) = recorded {
                log(&format!("{}: change: {err}", submission.push_op));
            }
        }
    }

    /// Seals the Launch's capsule, then each submission intent's. Every
    /// Launch event queued before has been applied when the jobs run.
    fn seal(&self, launch: &LaunchId) -> Result<Vec<u64>> {
        let id = launch.clone();
        self.ask(move |e| {
            let mut sealed = vec![e.seal_capsule(&Subject::launch(&id))?.id];
            let mut ops: Vec<OpId> = Vec::new();
            for submission in e.submissions(&id)? {
                ops.push(submission.push_op);
                ops.extend(submission.pr_op);
            }
            for op in ops {
                sealed.push(e.seal_capsule(&Subject::intent(&op))?.id);
            }
            Ok(sealed)
        })
    }
}

fn launch_error(err: crate::supervisor::LaunchError) -> Error {
    Error::Invalid(format!("launch: {err}"))
}

fn write_private(path: &std::path::Path, contents: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(io_at(path))?;
    fs::set_permissions(path, Permissions::from_mode(0o600)).map_err(io_at(path))?;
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
        send(TryMessage::Excerpt(redacted.text().to_owned()));
        let id = self.launch.clone();
        if let Err(err) = self.daemon.ask(move |e| e.record_redacted(&id, &redacted)) {
            log(&format!("{}: excerpt: {err}", self.launch));
        }
    }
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
