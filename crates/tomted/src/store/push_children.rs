//! Immutable spawn evidence. Written before a push is journaled as executing.

use rusqlite::{OptionalExtension, params};
use tomte_core::ids::OpId;

use super::Store;
use crate::Result;
use crate::quiescence::{BootWitness, PushChild, PushProof};

pub(super) fn insert_witness(
    conn: &rusqlite::Connection,
    op: &OpId,
    witness: &BootWitness,
) -> Result<()> {
    conn.execute(
        "INSERT INTO push_boot_witnesses(op_id,machine_id,boot_id) VALUES (?1,?2,?3)",
        params![op.as_str(), witness.machine, witness.boot],
    )?;
    Ok(())
}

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

    pub(crate) fn push_proof(&self, op: &OpId) -> Result<PushProof> {
        let witness = self
            .conn
            .query_row(
                "SELECT machine_id,boot_id FROM push_boot_witnesses WHERE op_id=?1",
                [op.as_str()],
                |row| {
                    Ok(BootWitness {
                        machine: row.get(0)?,
                        boot: row.get(1)?,
                    })
                },
            )
            .optional()?;
        let child = self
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
            .optional()?;
        Ok(PushProof { child, witness })
    }
}
