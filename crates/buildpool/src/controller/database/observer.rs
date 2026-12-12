use super::Database;
use crate::{Config, config::Provider, observer_telemetry::ProviderWorker};
use anyhow::Result;
use rusqlite::{Connection, params};
use serde::Serialize;
use std::collections::BTreeMap;

#[cfg(test)]
mod tests;

const HOUR_MS: usize = 3_600_000;
const RECENT_LIMIT: i64 = 25;
const WORKER_FRESHNESS_MS: i64 = 120_000;

#[derive(Serialize)]
pub(in crate::controller) struct Snapshot {
    schema_version: u8,
    observed_at_ms: i64,
    controller_id: String,
    controller_version: &'static str,
    queue: Queue,
    jobs: Jobs,
    workers: Vec<Worker>,
}

#[derive(Serialize)]
struct Queue {
    queued: i64,
    scheduling: i64,
    running: i64,
    cancelling: i64,
    oldest_wait_ms: Option<i64>,
}

#[derive(Serialize)]
struct Jobs {
    from_ms: i64,
    to_ms: i64,
    #[serde(flatten)]
    totals: JobCounts,
    buckets: Vec<JobBucket>,
    recent: Vec<RecentJob>,
}

#[derive(Default, Serialize)]
struct JobCounts {
    succeeded: i64,
    failed: i64,
    interrupted: i64,
    cancelled: i64,
}

#[derive(Serialize)]
struct JobBucket {
    start_ms: i64,
    #[serde(flatten)]
    counts: JobCounts,
}

#[derive(Serialize)]
struct RecentJob {
    id: i64,
    status: String,
    submitted_ms: i64,
    started_ms: Option<i64>,
    finished_ms: Option<i64>,
    worker: Option<String>,
    operation: Option<String>,
    attempts: Vec<ObservedAttempt>,
}

// Keep the observer independent of the full submission, event and attempt payloads.
#[derive(Serialize)]
struct ObservedAttempt {
    number: u16,
    worker: Option<String>,
    platform: String,
    outcome: crate::Outcome,
    finished_ms: u64,
    timing: crate::Timing,
}

#[derive(Serialize)]
pub(in crate::controller) struct Worker {
    id: String,
    name: String,
    provider: Provider,
    platform: String,
    state: &'static str,
    maintenance: Option<&'static str>,
    slots: u16,
    leased: i64,
}

impl Worker {
    pub(in crate::controller) fn from_provider(item: ProviderWorker, observed_at_ms: i64) -> Self {
        let state = if observed_at_ms.saturating_sub(item.observed_ms) > WORKER_FRESHNESS_MS {
            "unknown"
        } else {
            match item.lifecycle.as_str() {
                "running" => "running",
                "pending" | "starting" => "starting",
                "stopping" => "stopping",
                "stopped" => "stopped",
                "shutting-down" | "terminated" | "gone" | "offline" => "offline",
                _ => "unknown",
            }
        };
        Self {
            id: item.worker.clone(),
            name: item.worker,
            provider: item.provider,
            platform: item.platform,
            state,
            maintenance: None,
            slots: item.slots,
            leased: 0,
        }
    }
}

impl Database {
    pub(in crate::controller) fn observer_id(&self) -> Result<String> {
        self.transaction(|tx| {
            tx.execute(
                "INSERT INTO controller_state(key, value) VALUES('observer.id.v1', randomblob(16))
                 ON CONFLICT(key) DO NOTHING",
                [],
            )?;
            Ok(tx.query_row(
                "SELECT lower(hex(value)) FROM controller_state WHERE key = 'observer.id.v1'",
                [],
                |row| row.get(0),
            )?)
        })
    }

    pub(in crate::controller) fn observer_snapshot(
        &self,
        controller_id: String,
        observed_at_ms: i64,
        from_ms: i64,
        to_ms: i64,
        workers: Vec<Worker>,
    ) -> Result<Snapshot> {
        self.read(|conn| {
            Ok(Snapshot {
                schema_version: 1,
                observed_at_ms,
                controller_id,
                controller_version: env!("CARGO_PKG_VERSION"),
                queue: queue(conn, observed_at_ms)?,
                jobs: jobs(conn, from_ms, to_ms)?,
                workers: worker_states(conn, workers)?,
            })
        })
    }
}

fn queue(conn: &Connection, observed_at_ms: i64) -> Result<Queue> {
    Ok(conn.query_row(
        "SELECT
            (SELECT count(*) FROM jobs WHERE status = 'queued'),
            (SELECT count(*) FROM jobs WHERE status = 'scheduling'),
            (SELECT count(*) FROM jobs WHERE status = 'running'),
            (SELECT count(*) FROM jobs WHERE status = 'cancelling'),
            (SELECT min(submitted_ms) FROM jobs WHERE status IN ('queued', 'scheduling'))",
        [],
        |row| {
            let oldest: Option<i64> = row.get(4)?;
            Ok(Queue {
                queued: row.get(0)?,
                scheduling: row.get(1)?,
                running: row.get(2)?,
                cancelling: row.get(3)?,
                oldest_wait_ms: oldest.map(|at| observed_at_ms.saturating_sub(at).max(0)),
            })
        },
    )?)
}

fn jobs(conn: &Connection, from_ms: i64, to_ms: i64) -> Result<Jobs> {
    let hour_ms = i64::try_from(HOUR_MS)?;
    let mut statement = conn.prepare(
        "SELECT finished_ms / ?3 * ?3,
                sum(status = 'succeeded'), sum(status = 'failed'),
                sum(status = 'interrupted'), sum(status = 'cancelled')
         FROM jobs
         WHERE finished_ms >= ?1 AND finished_ms < ?2
           AND status IN ('succeeded', 'failed', 'interrupted', 'cancelled')
         GROUP BY finished_ms / ?3",
    )?;
    let counts = statement.query_map(params![from_ms, to_ms, hour_ms], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            JobCounts {
                succeeded: row.get(1)?,
                failed: row.get(2)?,
                interrupted: row.get(3)?,
                cancelled: row.get(4)?,
            },
        ))
    })?;
    let mut counts = counts.collect::<rusqlite::Result<BTreeMap<_, _>>>()?;
    let mut totals = JobCounts::default();
    let first_bucket = from_ms - from_ms % hour_ms;
    let buckets = (first_bucket..to_ms)
        .step_by(HOUR_MS)
        .map(|start_ms| {
            let counts = counts.remove(&start_ms).unwrap_or_default();
            totals.succeeded += counts.succeeded;
            totals.failed += counts.failed;
            totals.interrupted += counts.interrupted;
            totals.cancelled += counts.cancelled;
            JobBucket { start_ms, counts }
        })
        .collect();
    Ok(Jobs {
        from_ms,
        to_ms,
        totals,
        buckets,
        recent: recent_jobs(conn, from_ms, to_ms)?,
    })
}

fn recent_jobs(conn: &Connection, from_ms: i64, to_ms: i64) -> Result<Vec<RecentJob>> {
    let mut statement = conn.prepare(
        "WITH completed AS (
             SELECT id, status, submitted_ms, started_ms, finished_ms, worker, finished_ms AS activity_ms
             FROM jobs WHERE finished_ms >= ?1 AND finished_ms < ?2
             ORDER BY finished_ms DESC, id DESC LIMIT ?3
         ), open AS (
             SELECT id, status, submitted_ms, started_ms, finished_ms, worker,
                    coalesce(started_ms, submitted_ms) AS activity_ms
             FROM jobs WHERE status IN ('queued', 'scheduling', 'running', 'cancelling')
                 AND submitted_ms < ?2 AND finished_ms IS NULL
             ORDER BY activity_ms DESC, id DESC LIMIT ?3
         )
         SELECT * FROM completed UNION ALL SELECT * FROM open
         ORDER BY activity_ms DESC, id DESC LIMIT ?3",
    )?;
    // Only recognize fixed labels. Never return submitted paths, scripts or arguments.
    let mut operation = conn.prepare(
        "SELECT CASE WHEN json_valid(spec) THEN
            CASE json_extract(spec, '$.job.argv[0]')
                WHEN 'cargo' THEN CASE json_extract(spec, '$.job.argv[1]')
                    WHEN 'build' THEN 'Cargo build' WHEN 'test' THEN 'Cargo test'
                    WHEN 'clippy' THEN 'Clippy' WHEN 'check' THEN 'Cargo check'
                    ELSE 'Cargo' END
                WHEN 'sh' THEN 'Shell' WHEN 'bash' THEN 'Shell'
                WHEN 'make' THEN 'Make' WHEN 'xcodebuild' THEN 'Xcode'
                WHEN 'npm' THEN 'npm' WHEN 'go' THEN 'Go'
            END END FROM jobs WHERE id = ?1",
    )?;
    // Bound both the history read and the observer response for high retry counts.
    let mut history = conn
        .prepare("SELECT record FROM attempts WHERE job_id = ?1 ORDER BY number DESC LIMIT 16")?;
    let rows = statement.query_map(params![from_ms, to_ms, RECENT_LIMIT], |row| {
        let id: i64 = row.get(0)?;
        let mut attempts = Vec::new();
        let mut records = history.query([id])?;
        while let Some(record) = records.next()? {
            let raw: String = record.get(0)?;
            // A legacy record with an incompatible shape must not hide fleet health.
            if let Ok(attempt) = serde_json::from_str::<crate::Attempt>(&raw) {
                attempts.push(ObservedAttempt {
                    number: attempt.attempt,
                    worker: attempt.worker,
                    platform: attempt.platform,
                    outcome: attempt.outcome,
                    finished_ms: attempt.finished_ms,
                    timing: attempt.timing,
                });
            }
        }
        attempts.reverse();
        Ok(RecentJob {
            id,
            operation: operation.query_row([id], |row| row.get(0))?,
            attempts,
            status: row.get(1)?,
            submitted_ms: row.get(2)?,
            started_ms: row.get(3)?,
            finished_ms: row.get(4)?,
            worker: row.get(5)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn worker_states(conn: &Connection, inventory: Vec<Worker>) -> Result<Vec<Worker>> {
    let toml: String =
        conn.query_row("SELECT toml FROM config WHERE id = 1", [], |row| row.get(0))?;
    let config = Config::parse(&toml)?;
    let mut workers: BTreeMap<_, _> = inventory
        .into_iter()
        .map(|worker| (worker.id.clone(), worker))
        .collect();
    for item in config.workers {
        workers.entry(item.name.clone()).or_insert(Worker {
            id: item.name.clone(),
            name: item.name,
            provider: item.provider,
            platform: item.platform,
            state: "unknown",
            maintenance: None,
            slots: item.slots.get(),
            leased: 0,
        });
    }
    if let Some(aws) = config.aws {
        for item in aws.instances {
            let id = format!("ec2-{}", item.instance_id);
            let worker = workers.entry(id.clone()).or_insert_with(|| Worker {
                id,
                name: item.name.clone(),
                provider: Provider::Aws,
                platform: item.platform,
                state: "unknown",
                maintenance: None,
                slots: item.slots.get(),
                leased: 0,
            });
            worker.name = item.name;
        }
    }
    let mut statement = conn.prepare(
        "SELECT
            (SELECT count(*) FROM leases WHERE worker = ?1),
            EXISTS(SELECT 1 FROM worker_maintenance WHERE worker = ?1 AND paused_ms IS NOT NULL),
            EXISTS(SELECT 1 FROM workers WHERE name = ?1 AND draining),
            EXISTS(SELECT 1 FROM workers WHERE name = ?1 AND retiring)",
    )?;
    for worker in workers.values_mut() {
        let (leased, paused, draining, retiring): (i64, bool, bool, bool) = statement
            .query_row([&worker.id], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?;
        worker.leased = leased;
        worker.maintenance = match (retiring, draining, paused) {
            (true, _, _) => Some("retiring"),
            (false, true, _) => Some("draining"),
            (false, false, true) => Some("paused"),
            (false, false, false) => None,
        };
        // Maintenance can outlive the provider lifecycle, including an idle stop.
        if worker.state == "running"
            && let Some(maintenance) = worker.maintenance
        {
            worker.state = maintenance;
        }
    }
    Ok(workers.into_values().collect())
}
