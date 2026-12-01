//! The landing observer on a schedule (S1-10): one pass polls the PR of
//! every open Change with `forge::observe_change` and appends the event it
//! implies. `tomted serve` runs a pass every `observe_interval`; `tomte
//! status` runs one when no daemon serves the home.

use tomte_core::change::{Change, ChangeEvent};
use tomte_core::ids::{ObservedAt, OpId};

use crate::daemon::Daemon;
use crate::error::Result;
use crate::forge::{self, GitHub};
use crate::ids::now_ms;
use crate::store::change_label;

/// One pass for a running daemon; returns log lines.
pub fn observe(daemon: &std::sync::Arc<Daemon>) -> Vec<String> {
    tick(daemon, crate::scheduler::Dispatch::Attended)
}
pub(crate) fn tick(
    daemon: &std::sync::Arc<Daemon>,
    mode: crate::scheduler::Dispatch,
) -> Vec<String> {
    let mut lines = Vec::new();
    let mut readable = std::collections::BTreeSet::new();
    let mut observations = Vec::new();
    if let Some(broker) = &daemon.broker {
        let open = match daemon.ask(|e| e.open_changes()) {
            Ok(open) => open,
            Err(err) => return vec![format!("observer: {err}")],
        };
        for (op, change) in open {
            if daemon.draft_ci.is_some()
                && let Err(err) = broker.lane_source(&op)
            {
                lines.push(format!("change of {op}: {err}"));
                continue;
            }
            let Some(candidate) = change.state().candidate() else {
                continue;
            };
            let now = now_ms();
            let poll = broker.forge().pull(candidate.pr_number).and_then(|pr| {
                let event = forge::observed_pull(change.state(), pr.clone(), ObservedAt(now))?;
                Ok((pr, event))
            });
            match poll {
                Ok((_, Some(event))) => {
                    match crate::lanes::record_observed(daemon, op.clone(), change, event) {
                        Ok(Some(c)) => {
                            lines.push(format!("change of {op}: {}", change_label(c.state())))
                        }
                        Ok(None) => {}
                        Err(err) => lines.push(format!("change of {op}: {err}")),
                    }
                }
                Ok((pr, None)) => {
                    readable.insert(op.clone());
                    observations.push((op, change, pr, now));
                }
                Err(err) => lines.push(format!("change of {op}: forge poll failed: {err}")),
            }
        }
    }
    let selected = match daemon
        .scheduler
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .tick(daemon, readable, mode)
    {
        Ok(work) => work,
        Err(err) => {
            lines.push(format!("scheduler: {err}"));
            None
        }
    };
    let Some(broker) = &daemon.broker else {
        return lines;
    };
    let forge = broker.forge();
    for (op, change, pr, now) in observations {
        let Some(candidate) = change.state().candidate() else {
            continue;
        };

        if let Err(err) = crate::lanes::advance(daemon, &op, &change, None, selected.as_ref()) {
            lines.push(format!("lanes of {op}: {err}"));
        }
        let result = if let (Some(policy), Some(binding)) = (
            &daemon.draft_ci,
            tomte_core::evidence::EvidenceBinding::current(&change),
        ) {
            match forge.draft_ci_for_pull(pr, &binding, candidate.target_ref.as_str(), policy) {
                Ok(obs) => {
                    let key = op.clone();
                    let ci_policy = policy.clone();
                    daemon
                        .ask(move |e| e.store.record_lane_ci(&key, &obs, &ci_policy, now))
                        .and_then(|()| {
                            crate::lanes::advance(daemon, &op, &change, Some(policy), None)
                        })
                }
                Err(err) => {
                    lines.push(format!("draft CI of {op}: {err}"));
                    // The reviewer may have exited during the CI read.
                    crate::lanes::advance(daemon, &op, &change, None, None)
                }
            }
        } else {
            Ok(())
        };
        if let Err(err) = result {
            lines.push(format!("change of {op}: {err}"));
        }
    }
    lines
}

/// One pass over `open` Changes, recording each event through `record`.
/// A poll that fails leaves its Change as it was; the next pass retries.
pub fn observe_with(
    forge: &GitHub,
    open: Vec<(OpId, Change)>,
    mut record: impl FnMut(&OpId, &ChangeEvent) -> Result<Change>,
) -> Vec<String> {
    let mut lines = Vec::new();
    for (op, change) in open {
        match forge::observe_change(forge, change.state(), ObservedAt(now_ms())) {
            Ok(None) => {}
            Ok(Some(event)) => match record(&op, &event) {
                Ok(next) => lines.push(format!("change of {op}: {}", change_label(next.state()))),
                Err(err) => lines.push(format!("change of {op}: {err}")),
            },
            Err(err) => lines.push(format!("change of {op}: forge poll failed: {err}")),
        }
    }
    lines
}
