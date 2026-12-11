use super::{
    ControllerConfig, JobEvent, JobTimings, JobView, StartupPause, StorageResult, StoredSubmission,
};
use crate::{
    Attempt, Config, Outcome, Timing,
    queue::{Request, now_ms},
    slots,
};
use anyhow::{Context, Result, bail, ensure};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use serde_json::{Value, json};
use std::{
    fs::File,
    num::NonZeroUsize,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::sync::Notify;

pub(super) mod maintenance;
pub(super) mod submission;
#[cfg(test)]
mod timings_tests;

pub(crate) struct Claimed {
    pub id: i64,
    pub job: StoredSubmission,
    pub request: Request,
    pub paused_queue_ms: u64,
}

#[derive(Clone)]
pub(crate) struct Database(Arc<Inner>);

struct Inner {
    connection: Mutex<Connection>,
    _owner: File,
    path: PathBuf,
    notify: Notify,
}

const JOB_FIELDS: &str = "id, status, config_version, submitted_ms, started_ms, finished_ms,
    worker, slot, error, CASE WHEN json_valid(spec) THEN
        CAST(json_extract(spec, '$.options.wait_for_slot.secs') * 1000 +
             (json_extract(spec, '$.options.wait_for_slot.nanos') + 999999) / 1000000 AS INTEGER)
    END AS queue_budget_ms";

const MAX_IN_FLIGHT_KEY: &str = "max-in-flight";

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS config (
    id INTEGER PRIMARY KEY CHECK (id = 1),
    version INTEGER NOT NULL,
    toml TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS config_history (version INTEGER PRIMARY KEY, toml TEXT NOT NULL, created_ms INTEGER NOT NULL);
CREATE TABLE IF NOT EXISTS jobs (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    status TEXT NOT NULL CHECK (status IN ('queued','scheduling','running','cancelling','succeeded','failed','cancelled','interrupted')),
    config_version INTEGER NOT NULL,
    submitted_ms INTEGER NOT NULL,
    started_ms INTEGER,
    finished_ms INTEGER,
    worker TEXT,
    slot INTEGER,
    spec TEXT NOT NULL,
    request TEXT NOT NULL,
    result TEXT,
    error TEXT
);
CREATE INDEX IF NOT EXISTS jobs_by_status ON jobs(status, id);
CREATE VIEW IF NOT EXISTS job_metrics AS
    SELECT id AS job_id, status, config_version, worker, submitted_ms, started_ms, finished_ms,
           started_ms - submitted_ms AS first_start_wait_ms,
           finished_ms - submitted_ms AS elapsed_ms,
           json_extract(spec,'$.job.source') AS source,
           json_extract(spec,'$.job.argv') AS argv,
           json_extract(request,'$.platform') AS platform
    FROM jobs;
CREATE TABLE IF NOT EXISTS events (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id INTEGER NOT NULL REFERENCES jobs(id),
    at_ms INTEGER NOT NULL,
    kind TEXT NOT NULL,
    data TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS events_by_job ON events(job_id, id);
CREATE TABLE IF NOT EXISTS attempts (
    job_id INTEGER NOT NULL REFERENCES jobs(id),
    number INTEGER NOT NULL,
    record TEXT NOT NULL,
    finished_ms INTEGER GENERATED ALWAYS AS (json_extract(record,'$.finished_ms')) VIRTUAL,
    worker TEXT GENERATED ALWAYS AS (json_extract(record,'$.worker')) VIRTUAL,
    provider TEXT GENERATED ALWAYS AS (json_extract(record,'$.provider')) VIRTUAL,
    market TEXT GENERATED ALWAYS AS (json_extract(record,'$.market')) VIRTUAL,
    platform TEXT GENERATED ALWAYS AS (json_extract(record,'$.platform')) VIRTUAL,
    outcome TEXT GENERATED ALWAYS AS (json_extract(record,'$.outcome')) VIRTUAL,
    queue_ms INTEGER GENERATED ALWAYS AS (json_extract(record,'$.timing.queue_ms')) VIRTUAL,
    connection_ms INTEGER GENERATED ALWAYS AS (json_extract(record,'$.timing.connection_ms')) VIRTUAL,
    aws_start_to_ready_ms INTEGER GENERATED ALWAYS AS (json_extract(record,'$.timing.aws_start_to_ready_ms')) VIRTUAL,
    source_sync_ms INTEGER GENERATED ALWAYS AS (json_extract(record,'$.timing.source_sync_ms')) VIRTUAL,
    source_uploaded_bytes INTEGER GENERATED ALWAYS AS (json_extract(record,'$.timing.source_uploaded_bytes')) VIRTUAL,
    environment_ms INTEGER GENERATED ALWAYS AS (json_extract(record,'$.timing.environment_ms')) VIRTUAL,
    execution_request_ms INTEGER GENERATED ALWAYS AS (json_extract(record,'$.timing.execution_request_ms')) VIRTUAL,
    export_ms INTEGER GENERATED ALWAYS AS (json_extract(record,'$.timing.export_ms')) VIRTUAL,
    total_ms INTEGER GENERATED ALWAYS AS (json_extract(record,'$.timing.total_ms')) VIRTUAL,
    forced_execution INTEGER GENERATED ALWAYS AS (json_extract(record,'$.timing.forced_execution')) VIRTUAL,
    PRIMARY KEY(job_id, number)
);
CREATE INDEX IF NOT EXISTS attempts_by_finish ON attempts(finished_ms);
CREATE TABLE IF NOT EXISTS leases (
    worker TEXT NOT NULL,
    slot INTEGER NOT NULL,
    job_id INTEGER REFERENCES jobs(id),
    PRIMARY KEY(worker, slot)
);
CREATE TABLE IF NOT EXISTS gates (name TEXT PRIMARY KEY);
CREATE TABLE IF NOT EXISTS workers (
    name TEXT PRIMARY KEY,
    activity_ms INTEGER NOT NULL,
    draining INTEGER NOT NULL DEFAULT 0,
    retiring INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS controller_state (key TEXT PRIMARY KEY, value BLOB NOT NULL);
CREATE TABLE IF NOT EXISTS controller_maintenance (
    generation INTEGER PRIMARY KEY CHECK (generation > 0),
    paused_ms INTEGER NOT NULL,
    resumed_ms INTEGER CHECK (resumed_ms >= paused_ms)
);
CREATE UNIQUE INDEX IF NOT EXISTS one_active_maintenance
    ON controller_maintenance((1)) WHERE resumed_ms IS NULL;
CREATE TABLE IF NOT EXISTS worker_maintenance (
    worker TEXT PRIMARY KEY,
    generation INTEGER NOT NULL CHECK (generation > 0),
    paused_ms INTEGER
);
CREATE TABLE IF NOT EXISTS job_submissions (
    key TEXT PRIMARY KEY,
    fingerprint BLOB NOT NULL CHECK (length(fingerprint) = 32),
    job_id INTEGER NOT NULL REFERENCES jobs(id)
);
PRAGMA user_version = 1;
"#;

pub(super) fn timestamp_ms(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

fn job_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<JobView> {
    Ok(JobView {
        id: row.get(0)?,
        status: row.get(1)?,
        config_version: row.get(2)?,
        submitted_ms: row.get(3)?,
        queue_budget_ms: row
            .get::<_, Option<i64>>("queue_budget_ms")?
            .and_then(|budget| u64::try_from(budget).ok()),
        started_ms: row.get(4)?,
        finished_ms: row.get(5)?,
        worker: row.get(6)?,
        slot: row.get(7)?,
        error: row.get(8)?,
    })
}

fn attempts_for(conn: &Connection, id: i64) -> Result<Vec<Attempt>> {
    let mut stmt = conn.prepare("SELECT record FROM attempts WHERE job_id=?1 ORDER BY number")?;
    let rows = stmt.query_map([id], |row| row.get::<_, String>(0))?;
    rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
}

fn duration_ms(from: i64, to: i64) -> Option<u64> {
    to.checked_sub(from)
        .and_then(|span| u64::try_from(span).ok())
}

fn event(connection: &Connection, job: i64, kind: &str, data: &Value) -> Result<()> {
    connection.execute(
        "INSERT INTO events(job_id, at_ms, kind, data) VALUES(?1,?2,?3,?4)",
        params![
            job,
            timestamp_ms(now_ms()),
            kind,
            serde_json::to_string(data)?
        ],
    )?;
    Ok(())
}

fn record_in(connection: &Connection, id: i64, attempt: &Attempt) -> Result<()> {
    connection.execute(
        "INSERT INTO attempts(job_id,number,record) VALUES(?1,?2,?3)",
        params![id, attempt.attempt, serde_json::to_string(attempt)?],
    )?;
    event(connection, id, "attempt", &serde_json::to_value(attempt)?)
}

/// Moves a job to its terminal state and records the event, inside the caller's transaction.
fn finish_in(
    tx: &Transaction<'_>,
    id: i64,
    result: Result<StorageResult>,
    shutdown: bool,
    now: u64,
) -> Result<()> {
    let status: String = tx.query_row("SELECT status FROM jobs WHERE id=?1", [id], |row| {
        row.get(0)
    })?;
    let (status, result, error) = match status.as_str() {
        "cancelling" => ("cancelled", None, None),
        "queued" | "scheduling" | "running" => match result {
            Ok(result) => (
                if result.command.exit_code == 0 {
                    "succeeded"
                } else {
                    "failed"
                },
                Some(serde_json::to_string(&result)?),
                None,
            ),
            Err(_) if shutdown => (
                "interrupted",
                None,
                Some("controller shutting down".to_owned()),
            ),
            Err(error) => ("failed", None, Some(format!("{error:#}"))),
        },
        _ => return Ok(()),
    };
    tx.execute(
        "UPDATE jobs SET status=?1,result=?2,error=?3,finished_ms=?4 WHERE id=?5",
        params![status, result, error, timestamp_ms(now), id],
    )?;
    event(tx, id, status, &json!({"error":error}))
}

impl Database {
    pub(crate) fn open(path: &Path, initial_config: &str) -> Result<Self> {
        Self::open_controller(path, initial_config, None)
    }

    pub(crate) fn open_for_startup(
        path: &Path,
        initial_config: &str,
        pause: StartupPause,
    ) -> Result<Self> {
        Self::open_controller(path, initial_config, Some(pause))
    }

    fn open_controller(
        path: &Path,
        initial_config: &str,
        pause: Option<StartupPause>,
    ) -> Result<Self> {
        if pause.is_none() {
            if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
                std::fs::create_dir_all(parent)?;
            }
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(false)
                .mode(0o600)
                .open(path)?;
        }
        // A controller exclusively owns its canonical database path.
        let path = path
            .canonicalize()
            .context("locating controller database")?;
        let mut owner_path = path.as_os_str().to_os_string();
        owner_path.push(".owner");
        let owner = slots::lock(Path::new(&owner_path), false)?
            .context("a controller already owns this database")?;
        let mut conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(Duration::from_secs(2))?;
        if let Some(pause) = pause {
            let metadata = path.metadata()?;
            ensure!(
                metadata.dev() == pause.database_device && metadata.ino() == pause.database_inode,
                "controller database file differs from the recorded drain"
            );
            maintenance::check_startup_pause(&conn, pause)?;
        }
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA foreign_keys=ON;")?;
        let version: i64 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        ensure!(version <= 1, "database uses a newer schema version");
        conn.execute_batch(SCHEMA)?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous: Option<String> = tx
            .query_row("SELECT toml FROM config WHERE id=1", [], |row| row.get(0))
            .optional()?;
        Config::parse(previous.as_deref().unwrap_or(initial_config))?;
        tx.execute(
            "INSERT OR IGNORE INTO config(id,version,toml) VALUES (1,1,?1)",
            [initial_config],
        )?;
        tx.execute("INSERT OR IGNORE INTO config_history(version,toml,created_ms) SELECT version,toml,?1 FROM config WHERE id=1", [timestamp_ms(now_ms())])?;
        let interrupted = {
            let mut stmt = tx.prepare(
                "SELECT id,status FROM jobs WHERE status IN ('scheduling','running','cancelling')",
            )?;
            stmt.query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (id, previous) in interrupted {
            let status = if previous == "cancelling" {
                "cancelled"
            } else {
                "interrupted"
            };
            tx.execute(
                "UPDATE jobs SET status=?1, finished_ms=?2,error='controller restarted' WHERE id=?3",
                params![status, timestamp_ms(now_ms()), id],
            )?;
            event(&tx, id, status, &json!({"reason": "controller restarted"}))?;
        }
        // A restarted controller will only dispatch queued commands. The
        // status of executions abandoned by a prior process is uncertain.
        tx.execute_batch("DELETE FROM leases; DELETE FROM gates;")?;
        tx.commit()?;
        Ok(Self(Arc::new(Inner {
            connection: Mutex::new(conn),
            _owner: owner,
            path,
            notify: Notify::new(),
        })))
    }

    pub(crate) fn internal_paths(&self) -> Vec<PathBuf> {
        ["", ".owner", "-wal", "-shm", "-journal"]
            .into_iter()
            .map(|suffix| {
                let mut path = self.0.path.as_os_str().to_os_string();
                path.push(suffix);
                PathBuf::from(path)
            })
            .collect()
    }

    pub(crate) fn read<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let conn = self
            .0
            .connection
            .lock()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        f(&conn)
    }

    pub(crate) fn transaction<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let mut conn = self
            .0
            .connection
            .lock()
            .map_err(|_| anyhow::anyhow!("database lock poisoned"))?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = f(&tx)?;
        tx.commit()?;
        Ok(value)
    }

    pub(crate) fn notify(&self) -> &Notify {
        &self.0.notify
    }

    pub(crate) fn max_in_flight(&self) -> Result<Option<NonZeroUsize>> {
        let value: Option<Vec<u8>> = self.read(|conn| {
            Ok(conn
                .query_row(
                    "SELECT value FROM controller_state WHERE key=?1",
                    [MAX_IN_FLIGHT_KEY],
                    |row| row.get(0),
                )
                .optional()?)
        })?;
        value
            .map(|value| {
                serde_json::from_slice(&value).context("reading saved controller capacity")
            })
            .transpose()
    }

    pub(crate) fn set_max_in_flight(&self, limit: NonZeroUsize) -> Result<()> {
        self.transaction(|tx| {
            tx.execute(
                "INSERT INTO controller_state(key,value) VALUES(?1,?2) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                params![MAX_IN_FLIGHT_KEY, serde_json::to_vec(&limit)?],
            )?;
            Ok(())
        })
    }

    pub(crate) fn config(&self) -> Result<ControllerConfig> {
        self.read(|conn| {
            Ok(
                conn.query_row("SELECT version,toml FROM config WHERE id=1", [], |row| {
                    Ok(ControllerConfig {
                        version: row.get(0)?,
                        toml: row.get(1)?,
                    })
                })?,
            )
        })
    }

    pub(crate) fn replace_config(
        &self,
        expected: i64,
        contents: &str,
    ) -> Result<Option<ControllerConfig>> {
        self.transaction(|tx| {
            let busy: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM jobs WHERE status IN ('queued','scheduling','running','cancelling'))",[],|row|row.get(0))?;
            if busy { return Ok(None); }
            let count = tx.execute(
                "UPDATE config SET version=version+1,toml=?1 WHERE id=1 AND version=?2", params![contents, expected],
            )?;
            if count != 1 { return Ok(None); }
            tx.execute("INSERT INTO config_history(version,toml,created_ms) SELECT version,toml,?1 FROM config WHERE id=1", [timestamp_ms(now_ms())])?;
            tx.execute("DELETE FROM controller_state WHERE key='aws-inventory.json'", [])?;
            Ok(Some(ControllerConfig { version: expected + 1, toml: contents.into() }))
        })
    }

    pub(crate) fn list(&self, before: Option<i64>, limit: u32) -> Result<Vec<JobView>> {
        self.read(|conn| {
            let mut stmt = conn.prepare(&format!(
                "SELECT {JOB_FIELDS} FROM jobs WHERE id<?1 ORDER BY id DESC LIMIT ?2"
            ))?;
            Ok(stmt
                .query_map(params![before.unwrap_or(i64::MAX), limit], job_row)?
                .collect::<rusqlite::Result<_>>()?)
        })
    }

    pub(crate) fn job(&self, id: i64) -> Result<Option<JobView>> {
        self.read(|conn| {
            Ok(conn
                .query_row(
                    &format!("SELECT {JOB_FIELDS} FROM jobs WHERE id=?1"),
                    [id],
                    job_row,
                )
                .optional()?)
        })
    }

    pub(crate) fn result(&self, id: i64) -> Result<Option<StorageResult>> {
        self.read(|conn| {
            let result: Option<String> = conn
                .query_row("SELECT result FROM jobs WHERE id=?1", [id], |row| {
                    row.get(0)
                })
                .optional()?
                .flatten();
            result
                .map(|result| serde_json::from_str(&result).map_err(Into::into))
                .transpose()
        })
    }

    /// Claims the oldest queued job. A job whose stored spec or request no longer parses
    /// is failed inside the same transaction and skipped, so one bad row never stops the
    /// scheduler and never sits in `scheduling`.
    pub(crate) fn claim(&self) -> Result<Option<Claimed>> {
        let (claimed, changed) = self.transaction(|tx| {
            if maintenance::admission_paused(tx)? {
                return Ok((None, false));
            }
            let select = format!(
                "SELECT id,spec,request,{credit} FROM jobs WHERE status='queued' ORDER BY id LIMIT 1",
                credit = maintenance::QUEUE_CREDIT,
            );
            let mut changed = false;
            loop {
                let row: Option<(i64, String, String, i64)> = tx
                    .query_row(
                        &select,
                        [timestamp_ms(now_ms())],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .optional()?;
                let Some((id, spec, request, paused_queue_ms)) = row else {
                    return Ok((None, changed));
                };
                tx.execute("UPDATE jobs SET status='scheduling' WHERE id=?1", [id])?;
                changed = true;
                let parsed = serde_json::from_str(&spec)
                    .map_err(|error| ("spec", error))
                    .and_then(|job| {
                        let request = serde_json::from_str(&request)
                            .map_err(|error| ("request", error))?;
                        Ok((job, request))
                    });
                match parsed {
                    Ok((job, request)) => {
                        let paused_queue_ms = u64::try_from(paused_queue_ms)?;
                        event(tx, id, "scheduling", &json!({}))?;
                        return Ok((Some(Claimed { id, job, request, paused_queue_ms }), changed));
                    }
                    Err((part, error)) => finish_in(
                        tx,
                        id,
                        Err(anyhow::anyhow!(
                            "this job was stored by another Buildpool version and its stored {part} no longer parses ({error}); submit it again"
                        )),
                        false,
                        now_ms(),
                    )?,
                }
            }
        })?;
        if changed {
            self.notify().notify_waiters();
        }
        Ok(claimed)
    }

    pub(crate) fn waiting(&self, id: i64) -> Result<()> {
        let changed = self.transaction(|tx| {
            let status: String =
                tx.query_row("SELECT status FROM jobs WHERE id=?1", [id], |row| {
                    row.get(0)
                })?;
            match status.as_str() {
                "scheduling" => Ok(false),
                "running" => {
                    tx.execute(
                        "UPDATE jobs SET status='scheduling',worker=NULL,slot=NULL WHERE id=?1",
                        [id],
                    )?;
                    event(tx, id, "scheduling", &json!({"reason": "retry"}))?;
                    Ok(true)
                }
                _ => bail!("job is no longer eligible to run"),
            }
        })?;
        if changed {
            self.notify().notify_waiters();
        }
        Ok(())
    }

    pub(crate) fn running(&self, id: i64, worker: &str, slot: u16) -> Result<()> {
        self.transaction(|tx| {
            let row = tx.execute("UPDATE jobs SET status='running',worker=?1,slot=?2,started_ms=COALESCE(started_ms,?3) WHERE id=?4 AND status='scheduling'",
                params![worker,slot,timestamp_ms(now_ms()),id])?;
            ensure!(row == 1, "job is no longer eligible to run");
            let lease = tx.execute("UPDATE leases SET job_id=?1 WHERE worker=?2 AND slot=?3 AND job_id IS NULL",
                params![id, worker, slot])?;
            ensure!(lease == 1, "the worker slot lease was lost");
            event(tx, id, "running", &json!({"worker":worker,"slot":slot}))
        })?;
        self.notify().notify_waiters();
        Ok(())
    }

    pub(crate) fn cancel(&self, id: i64) -> Result<Option<JobView>> {
        let view = self.transaction(|tx| {
            let status: Option<String> = tx
                .query_row("SELECT status FROM jobs WHERE id=?1", [id], |row| {
                    row.get(0)
                })
                .optional()?;
            let Some(status) = status else {
                return Ok(None);
            };
            match status.as_str() {
                "queued" => {
                    tx.execute(
                        "UPDATE jobs SET status='cancelled',finished_ms=?1 WHERE id=?2",
                        params![timestamp_ms(now_ms()), id],
                    )?;
                    event(tx, id, "cancelled", &json!({}))?;
                }
                "scheduling" | "running" => {
                    tx.execute("UPDATE jobs SET status='cancelling' WHERE id=?1", [id])?;
                    event(tx, id, "cancelling", &json!({}))?;
                }
                _ => {}
            }
            Ok(Some(tx.query_row(
                &format!("SELECT {JOB_FIELDS} FROM jobs WHERE id=?1"),
                [id],
                job_row,
            )?))
        })?;
        self.notify().notify_waiters();
        Ok(view)
    }

    pub(crate) fn finish(
        &self,
        id: i64,
        result: Result<StorageResult>,
        shutdown: bool,
    ) -> Result<()> {
        self.transaction(|tx| finish_in(tx, id, result, shutdown, now_ms()))?;
        self.notify().notify_waiters();
        Ok(())
    }

    /// Expire Spot jobs even when the runner has no room to claim them.
    pub(crate) fn expire_queued_spot(&self, now: u64) -> Result<()> {
        let changed = self.transaction(|tx| {
            if maintenance::admission_paused(tx)? {
                return Ok(false);
            }
            let mut stmt = tx.prepare(&format!(
                "SELECT id, request FROM
                 (SELECT {JOB_FIELDS}, request, {credit} AS paused_queue_ms
                  FROM jobs WHERE status='queued')
                 WHERE CASE WHEN json_valid(request) THEN
                     json_extract(request, '$.spot') = 1 AND queue_budget_ms > 0 AND
                     max(0, ?1 - submitted_ms - paused_queue_ms) >= queue_budget_ms
                 ELSE 0 END",
                credit = maintenance::QUEUE_CREDIT,
            ))?;
            let rows = stmt.query_map([timestamp_ms(now)], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })?;
            let rows = rows.collect::<rusqlite::Result<Vec<_>>>()?;
            let mut changed = false;
            for (id, request) in &rows {
                let Ok(request) = serde_json::from_str::<Request>(request) else {
                    continue;
                };
                let queue_ms = now.saturating_sub(request.submitted_ms);
                record_in(
                    tx,
                    *id,
                    &Attempt {
                        job: id.to_string(),
                        attempt: 1,
                        submitted_ms: request.submitted_ms,
                        finished_ms: now,
                        platform: request.platform,
                        worker: None,
                        provider: None,
                        market: None,
                        outcome: Outcome::QueueDeadline,
                        timing: Timing {
                            queue_ms,
                            total_ms: queue_ms,
                            ..Timing::default()
                        },
                    },
                )?;
                finish_in(
                    tx,
                    *id,
                    Err(anyhow::anyhow!("job exceeded its queue deadline")),
                    false,
                    now,
                )?;
                changed = true;
            }
            Ok(changed)
        })?;
        if changed {
            self.notify().notify_waiters();
        }
        Ok(())
    }

    /// The requests of queued and scheduling jobs that need AWS. A row whose stored request
    /// no longer parses is skipped: `claim` fails it, so it must not break this call.
    pub(crate) fn pending(&self) -> Result<Vec<Request>> {
        self.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT request FROM jobs
                 WHERE status='scheduling' OR (status='queued' AND NOT ?1) ORDER BY id",
            )?;
            let rows = stmt.query_map([maintenance::admission_paused(conn)?], |row| {
                row.get::<_, String>(0)
            })?;
            let mut requests = Vec::new();
            for row in rows {
                if let Ok(request) = serde_json::from_str::<Request>(&row?)
                    && request.needs_aws()
                {
                    requests.push(request);
                }
            }
            Ok(requests)
        })
    }

    pub(crate) fn record(&self, id: i64, attempt: &Attempt) -> Result<()> {
        self.transaction(|tx| record_in(tx, id, attempt))?;
        self.notify().notify_waiters();
        Ok(())
    }

    pub(crate) fn attempts(&self, id: i64) -> Result<Vec<Attempt>> {
        self.read(|conn| attempts_for(conn, id))
    }

    pub(crate) fn timings(&self, id: i64) -> Result<Option<JobTimings>> {
        self.read(|conn| {
            let Some((job, claimed_ms)) = conn
                .query_row(
                    &format!(
                        "SELECT {JOB_FIELDS}, (SELECT at_ms FROM events \
                        WHERE job_id=?1 AND kind='scheduling' ORDER BY id LIMIT 1) AS claimed_ms \
                        FROM jobs WHERE id=?1"
                    ),
                    [id],
                    |row| Ok((job_row(row)?, row.get::<_, Option<i64>>("claimed_ms")?)),
                )
                .optional()?
            else {
                return Ok(None);
            };
            let observed_ms = timestamp_ms(now_ms());
            let end_ms = job.finished_ms.unwrap_or(observed_ms);
            let before_start_ms = job.started_ms.unwrap_or(end_ms);
            let attempts = attempts_for(conn, id)?;
            let queue_end_ms = claimed_ms.or_else(|| {
                let expired_in_queue = matches!(attempts.as_slice(), [attempt]
                    if attempt.outcome == Outcome::QueueDeadline);
                (job.started_ms.is_none()
                    && (attempts.is_empty() || expired_in_queue)
                    && matches!(job.status.as_str(), "queued" | "cancelled" | "failed"))
                .then_some(end_ms)
            });
            Ok(Some(JobTimings {
                elapsed_ms: duration_ms(job.submitted_ms, end_ms),
                first_start_wait_ms: job
                    .started_ms
                    .and_then(|started| duration_ms(job.submitted_ms, started)),
                controller_queue_ms: queue_end_ms
                    .filter(|end| *end <= before_start_ms)
                    .and_then(|end| duration_ms(job.submitted_ms, end)),
                admission_ms: claimed_ms
                    .filter(|claimed| *claimed >= job.submitted_ms)
                    .and_then(|claimed| duration_ms(claimed, before_start_ms)),
                after_first_start_ms: job
                    .started_ms
                    .and_then(|started| duration_ms(started, end_ms)),
                job,
                observed_ms,
                attempts: attempts.into_iter().map(Into::into).collect(),
            }))
        })
    }

    pub(crate) fn history(&self, since_ms: u64) -> Result<Vec<Attempt>> {
        self.read(|conn| {
            let mut stmt = conn.prepare("SELECT record FROM attempts WHERE finished_ms>=?1 ORDER BY finished_ms,job_id,number")?;
            let rows = stmt.query_map([timestamp_ms(since_ms)], |row| row.get::<_,String>(0))?;
            rows.map(|row| Ok(serde_json::from_str(&row?)?)).collect()
        })
    }

    pub(crate) fn changes(&self, job: i64, after: i64) -> Result<Vec<JobEvent>> {
        self.read(|conn| {
            let mut stmt = conn.prepare("SELECT id,at_ms,kind,data FROM events WHERE job_id=?1 AND id>?2 ORDER BY id LIMIT 32")?;
            let rows = stmt.query_map([job,after], |row| {
                Ok((row.get::<_,i64>(0)?,row.get::<_,i64>(1)?,row.get::<_,String>(2)?,row.get::<_,String>(3)?))
            })?;
            rows.map(|row| {
                let (id,at_ms,kind,data) = row?;
                Ok(JobEvent { id, at_ms, kind, data: serde_json::from_str(&data)? })
            }).collect()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ContainerSource, Job, Network, Networks};

    pub(super) const CONFIG: &str = r#"default_platform = "linux/amd64"
[[workers]]
name = "engine"
provider = "mac"
platform = "linux/amd64"
slots = 1"#;

    #[test]
    fn restart_keeps_queue_and_marks_claimed_commands_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("controller.sqlite");
        let db = Database::open(&path, CONFIG).unwrap();
        assert!(Database::open(&path, CONFIG).is_err());
        let spec = StoredSubmission {
            job: Job {
                source: dir.path().into(),
                container: ContainerSource::Image("alpine".into()),
                argv: vec!["true".into()],
                env: Default::default(),
                exclude: vec![],
                caches: Default::default(),
                output: None,
                fresh: false,
                network: Networks {
                    run: Network::None {},
                    build: Network::None {},
                },
            },
            options: Default::default(),
            storage: None,
        };
        let req = Request {
            platform: "linux/amd64".into(),
            provider: None,
            spot: false,
            submitted_ms: now_ms(),
        };
        let one = db.enqueue(&spec, &req).unwrap();
        let two = db.enqueue(&spec, &req).unwrap();
        assert!(db.replace_config(1, CONFIG).unwrap().is_none());
        assert_eq!(db.claim().unwrap().unwrap().id, one.id);
        drop(db);
        let db = Database::open(&path, CONFIG).unwrap();
        assert_eq!(db.job(one.id).unwrap().unwrap().status, "interrupted");
        assert_eq!(db.job(two.id).unwrap().unwrap().status, "queued");
        assert_eq!(db.cancel(two.id).unwrap().unwrap().status, "cancelled");
        assert_eq!(db.replace_config(1, CONFIG).unwrap().unwrap().version, 2);
        assert!(db.replace_config(1, CONFIG).unwrap().is_none());
    }

    #[test]
    fn a_stored_job_that_no_longer_parses_fails_and_the_scheduler_goes_on() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("controller.sqlite"), CONFIG).unwrap();
        let spec = StoredSubmission {
            job: Job {
                source: dir.path().into(),
                container: ContainerSource::Image("alpine".into()),
                argv: vec!["true".into()],
                env: Default::default(),
                exclude: vec![],
                caches: Default::default(),
                output: None,
                fresh: false,
                network: Networks {
                    run: Network::None {},
                    build: Network::None {},
                },
            },
            options: Default::default(),
            storage: None,
        };
        let req = Request {
            platform: "linux/amd64".into(),
            provider: None,
            spot: false,
            submitted_ms: now_ms(),
        };
        let bad_spec = db.enqueue(&spec, &req).unwrap();
        let bad_request = db.enqueue(&spec, &req).unwrap();
        let good = db.enqueue(&spec, &req).unwrap();
        db.transaction(|tx| {
            tx.execute(
                "UPDATE jobs SET spec='{\"job\":{}}' WHERE id=?1",
                [bad_spec.id],
            )?;
            tx.execute("UPDATE jobs SET request='{}' WHERE id=?1", [bad_request.id])?;
            Ok(())
        })
        .unwrap();
        assert_eq!(db.claim().unwrap().unwrap().id, good.id);
        for (id, part) in [(bad_spec.id, "spec"), (bad_request.id, "request")] {
            let failed = db.job(id).unwrap().unwrap();
            assert_eq!(failed.status, "failed");
            assert!(failed.error.unwrap().contains(&format!(
                "its stored {part} no longer parses (missing field"
            )),);
            let events = db.changes(id, 0).unwrap();
            assert_eq!(events.last().unwrap().kind, "failed");
        }
    }

    #[test]
    fn pending_skips_a_stored_job_that_no_longer_parses() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::open(&dir.path().join("controller.sqlite"), CONFIG).unwrap();
        let spec = StoredSubmission {
            job: Job {
                source: dir.path().into(),
                container: ContainerSource::Image("alpine".into()),
                argv: vec!["true".into()],
                env: Default::default(),
                exclude: vec![],
                caches: Default::default(),
                output: None,
                fresh: false,
                network: Networks {
                    run: Network::None {},
                    build: Network::None {},
                },
            },
            options: Default::default(),
            storage: None,
        };
        let req = Request {
            platform: "linux/amd64".into(),
            provider: None,
            spot: false,
            submitted_ms: now_ms(),
        };
        let bad = db.enqueue(&spec, &req).unwrap();
        db.enqueue(&spec, &req).unwrap();
        db.transaction(|tx| {
            tx.execute("UPDATE jobs SET request='{}' WHERE id=?1", [bad.id])?;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            db.pending().unwrap().len(),
            usize::from(req.needs_aws()),
            "only the good job is listed"
        );
    }
}
