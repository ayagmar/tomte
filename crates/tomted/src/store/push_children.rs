//! Immutable spawn evidence. Written before a push is journaled as executing.

use rusqlite::{OptionalExtension, params};
use tomte_core::ids::OpId;

use super::Store;
use crate::Result;
use crate::quiescence::PushChild;

impl Store {
    pub(crate) fn record_push_child(&mut self, op: &OpId, child: &PushChild) -> Result<()> {
        let fields = match child {
            PushChild::NotSpawned => (None, None, None),
            PushChild::Group {
                boot_id,
                pid_namespace,
                pgid,
            } => (Some(boot_id), Some(pid_namespace), Some(pgid)),
        };
        self.conn.execute(
            "INSERT INTO push_children(op_id,boot_id,pid_namespace,pgid) VALUES (?1,?2,?3,?4)",
            params![op.as_str(), fields.0, fields.1, fields.2],
        )?;
        Ok(())
    }

    pub(crate) fn push_child(&self, op: &OpId) -> Result<Option<PushChild>> {
        Ok(self
            .conn
            .query_row(
                "SELECT boot_id,pid_namespace,pgid FROM push_children WHERE op_id=?1",
                [op.as_str()],
                |row| {
                    Ok(match row.get::<_, Option<u32>>(2)? {
                        None => PushChild::NotSpawned,
                        Some(pgid) => PushChild::Group {
                            boot_id: row.get(0)?,
                            pid_namespace: row.get(1)?,
                            pgid,
                        },
                    })
                },
            )
            .optional()?)
    }
}
