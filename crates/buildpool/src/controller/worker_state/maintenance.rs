use super::{Database, timestamp_ms};
use crate::controller::WorkerMaintenance;
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use std::num::NonZeroU32;

fn status(conn: &Connection, worker: &str) -> Result<WorkerMaintenance> {
    let (generation, paused_since_ms): (Option<NonZeroU32>, Option<i64>) = conn
        .query_row(
            "SELECT generation,paused_ms FROM worker_maintenance WHERE worker=?1",
            [worker],
            |row| Ok((NonZeroU32::new(row.get(0)?), row.get(1)?)),
        )
        .optional()?
        .unwrap_or_default();
    let (leases, lifecycle_busy, provider_draining, provider_retiring): (i64, bool, bool, bool) =
        conn.query_row(
            "SELECT
                (SELECT count(*) FROM leases WHERE worker=?1),
                EXISTS(SELECT 1 FROM gates WHERE name=?1),
                EXISTS(SELECT 1 FROM workers WHERE name=?1 AND draining),
                EXISTS(SELECT 1 FROM workers WHERE name=?1 AND retiring)",
            [worker],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )?;
    Ok(WorkerMaintenance {
        worker: worker.into(),
        generation,
        paused_since_ms,
        leases,
        lifecycle_busy,
        provider_draining,
        provider_retiring,
        safe_to_stop: paused_since_ms.is_some()
            && leases == 0
            && !lifecycle_busy
            && !provider_draining
            && !provider_retiring,
    })
}

impl Database {
    pub(crate) fn worker_maintenance(&self, worker: &str) -> Result<WorkerMaintenance> {
        self.read(|conn| status(conn, worker))
    }

    pub(crate) fn change_worker_maintenance(
        &self,
        worker: &str,
        generation: NonZeroU32,
        pause: bool,
        now: u64,
    ) -> Result<Option<WorkerMaintenance>> {
        let changed = self.transaction(|tx| {
            let current = status(tx, worker)?;
            if pause {
                if current.generation == Some(generation) && current.paused_since_ms.is_some() {
                    return Ok(Some(current));
                }
                if current.generation >= Some(generation)
                    || current.paused_since_ms.is_some()
                    || current.lifecycle_busy
                    || current.provider_draining
                    || current.provider_retiring
                {
                    return Ok(None);
                }
                tx.execute(
                    "INSERT INTO worker_maintenance(worker,generation,paused_ms) VALUES (?1,?2,?3)
                     ON CONFLICT(worker) DO UPDATE SET generation=excluded.generation,paused_ms=excluded.paused_ms",
                    params![worker, generation.get(), timestamp_ms(now)],
                )?;
            } else {
                if current.generation != Some(generation) {
                    return Ok(None);
                }
                tx.execute(
                    "UPDATE worker_maintenance SET paused_ms=NULL WHERE worker=?1",
                    [worker],
                )?;
            }
            Ok(Some(status(tx, worker)?))
        })?;
        if changed.is_some() {
            self.notify().notify_waiters();
        }
        Ok(changed)
    }

    pub(crate) fn worker_maintenance_paused(&self, worker: &str) -> Result<bool> {
        self.read(|conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM worker_maintenance
                               WHERE worker=?1 AND paused_ms IS NOT NULL)",
                [worker],
                |row| row.get(0),
            )?)
        })
    }
}
