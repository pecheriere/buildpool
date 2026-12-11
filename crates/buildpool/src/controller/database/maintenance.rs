use super::{Database, timestamp_ms};
use crate::controller::{ControllerMaintenance, StartupPause};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use std::num::NonZeroU32;

#[cfg(test)]
mod tests;

// Only the part of a completed pause after a job's submission counts.
// ?1 is the time at which the queue wait is measured.
pub(in crate::controller) const QUEUE_CREDIT: &str = "
    COALESCE((
        SELECT sum(max(0, min(resumed_ms, ?1) - max(paused_ms, jobs.submitted_ms)))
        FROM controller_maintenance
        WHERE resumed_ms > jobs.submitted_ms
    ), 0)";

pub(in crate::controller) fn admission_paused(conn: &Connection) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM controller_maintenance WHERE resumed_ms IS NULL)",
        [],
        |row| row.get(0),
    )?)
}

fn latest(conn: &Connection) -> Result<(Option<NonZeroU32>, Option<i64>)> {
    Ok(conn
        .query_row(
            "SELECT generation, CASE WHEN resumed_ms IS NULL THEN paused_ms END
             FROM controller_maintenance ORDER BY generation DESC LIMIT 1",
            [],
            |row| Ok((NonZeroU32::new(row.get(0)?), row.get(1)?)),
        )
        .optional()?
        .unwrap_or_default())
}

fn status(conn: &Connection) -> Result<ControllerMaintenance> {
    let (generation, paused_since_ms) = latest(conn)?;
    let (queued, scheduling, running, cancelling, leases) = conn.query_row(
        "SELECT
            (SELECT count(*) FROM jobs WHERE status='queued'),
            (SELECT count(*) FROM jobs WHERE status='scheduling'),
            (SELECT count(*) FROM jobs WHERE status='running'),
            (SELECT count(*) FROM jobs WHERE status='cancelling'),
            (SELECT count(*) FROM leases)",
        [],
        |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        },
    )?;
    Ok(ControllerMaintenance {
        version: env!("CARGO_PKG_VERSION").into(),
        generation,
        paused_since_ms,
        queued,
        scheduling,
        running,
        cancelling,
        leases,
        safe_to_stop: paused_since_ms.is_some()
            && scheduling == 0
            && running == 0
            && cancelling == 0
            && leases == 0,
    })
}

pub(super) fn check_startup_pause(conn: &Connection, pause: StartupPause) -> Result<()> {
    let current = status(conn).context("reading required startup maintenance status")?;
    ensure!(
        current.generation == Some(pause.generation)
            && current.paused_since_ms == Some(pause.paused_since_ms)
            && current.safe_to_stop,
        "controller database does not contain the required completed drain"
    );
    Ok(())
}

impl Database {
    pub(crate) fn maintenance(&self) -> Result<ControllerMaintenance> {
        self.read(status)
    }

    /// A monotonic generation prevents a retry from reopening a completed pause
    /// or resuming a different deployment's pause.
    pub(crate) fn change_maintenance(
        &self,
        generation: NonZeroU32,
        pause: bool,
        now: u64,
    ) -> Result<Option<ControllerMaintenance>> {
        let view = self.transaction(|tx| {
            let (previous, paused_since_ms) = latest(tx)?;
            if pause {
                if previous == Some(generation) && paused_since_ms.is_some() {
                    return Ok(Some(status(tx)?));
                }
                if previous >= Some(generation) || paused_since_ms.is_some() {
                    return Ok(None);
                }
                tx.execute(
                    "INSERT INTO controller_maintenance (generation, paused_ms) VALUES (?1, ?2)",
                    params![generation.get(), timestamp_ms(now)],
                )?;
            } else {
                if previous != Some(generation) {
                    return Ok(None);
                }
                tx.execute(
                    "UPDATE controller_maintenance SET resumed_ms=max(paused_ms, ?2)
                     WHERE generation=?1 AND resumed_ms IS NULL",
                    params![generation.get(), timestamp_ms(now)],
                )?;
            }
            Ok(Some(status(tx)?))
        })?;
        if view.is_some() {
            self.notify().notify_waiters();
        }
        Ok(view)
    }
}
