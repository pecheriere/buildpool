use super::{Database, JOB_FIELDS, event, job_row, timestamp_ms};
use crate::{
    controller::{JobView, StoredSubmission},
    queue::Request,
};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::json;
use sha2::{Digest, Sha256};

pub(in crate::controller) struct SubmissionKey {
    key: String,
    fingerprint: [u8; 32],
}

impl SubmissionKey {
    pub(in crate::controller) fn new(key: String, kind: &str, body: &[u8]) -> Self {
        // Bind the exact request independently of the controller's serialization version.
        let mut hasher = Sha256::new();
        hasher.update(b"buildpool-submission/v1\0");
        hasher.update(kind.as_bytes());
        hasher.update(b"\0");
        hasher.update(body);
        Self {
            key,
            fingerprint: hasher.finalize().into(),
        }
    }
}

pub(in crate::controller) enum Replay {
    Unseen,
    Accepted(JobView),
    Conflict,
}

pub(in crate::controller) enum Enqueue {
    Created(JobView),
    Existing(JobView),
    Conflict,
}

fn replay_in(conn: &Connection, key: &SubmissionKey) -> Result<Replay> {
    let Some((fingerprint, id)) = conn
        .query_row(
            "SELECT fingerprint,job_id FROM job_submissions WHERE key=?1",
            [&key.key],
            |row| Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?
    else {
        return Ok(Replay::Unseen);
    };
    if fingerprint.as_slice() != key.fingerprint {
        return Ok(Replay::Conflict);
    }
    Ok(Replay::Accepted(conn.query_row(
        &format!("SELECT {JOB_FIELDS} FROM jobs WHERE id=?1"),
        [id],
        job_row,
    )?))
}

fn enqueue_in(tx: &Transaction<'_>, spec: &StoredSubmission, request: &Request) -> Result<JobView> {
    tx.execute(
        "INSERT INTO jobs(status,config_version,submitted_ms,spec,request)
         SELECT 'queued',version,?1,?2,?3 FROM config WHERE id=1",
        params![
            timestamp_ms(request.submitted_ms),
            serde_json::to_string(spec)?,
            serde_json::to_string(request)?
        ],
    )?;
    let id = tx.last_insert_rowid();
    event(tx, id, "queued", &json!({}))?;
    Ok(tx.query_row(
        &format!("SELECT {JOB_FIELDS} FROM jobs WHERE id=?1"),
        [id],
        job_row,
    )?)
}

impl Database {
    pub(crate) fn enqueue(&self, spec: &StoredSubmission, request: &Request) -> Result<JobView> {
        let job = self.transaction(|tx| enqueue_in(tx, spec, request))?;
        self.notify().notify_waiters();
        Ok(job)
    }

    pub(in crate::controller) fn submission(&self, key: &SubmissionKey) -> Result<Replay> {
        self.read(|conn| replay_in(conn, key))
    }

    pub(in crate::controller) fn submission_by_key(&self, key: &str) -> Result<Option<JobView>> {
        self.read(|conn| {
            Ok(conn
                .query_row(
                    &format!(
                        "SELECT {JOB_FIELDS} FROM jobs
                          WHERE id=(SELECT job_id FROM job_submissions WHERE key=?1)"
                    ),
                    [key],
                    job_row,
                )
                .optional()?)
        })
    }

    pub(in crate::controller) fn enqueue_keyed(
        &self,
        spec: &StoredSubmission,
        request: &Request,
        key: &SubmissionKey,
    ) -> Result<Enqueue> {
        let result = self.transaction(|tx| {
            match replay_in(tx, key)? {
                Replay::Accepted(job) => return Ok(Enqueue::Existing(job)),
                Replay::Conflict => return Ok(Enqueue::Conflict),
                Replay::Unseen => {}
            }
            let job = enqueue_in(tx, spec, request)?;
            tx.execute(
                "INSERT INTO job_submissions(key,fingerprint,job_id) VALUES (?1,?2,?3)",
                params![&key.key, key.fingerprint.as_slice(), job.id],
            )?;
            Ok(Enqueue::Created(job))
        })?;
        if matches!(&result, Enqueue::Created(_)) {
            self.notify().notify_waiters();
        }
        Ok(result)
    }
}
