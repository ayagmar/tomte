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
pub fn observe(daemon: &Daemon) -> Vec<String> {
    let Some(broker) = &daemon.broker else {
        return Vec::new();
    };
    let open = match daemon.ask(|e| e.open_changes()) {
        Ok(open) => open,
        Err(err) => return vec![format!("observer: {err}")],
    };
    observe_with(broker.forge(), open, |op, event| {
        let (op, event) = (op.clone(), event.clone());
        daemon.ask(move |e| e.record_change(&op, &event))
    })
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
