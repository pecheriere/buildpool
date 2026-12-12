use crate::{Market, Provider};
#[cfg(feature = "engine")]
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
#[cfg(feature = "engine")]
use std::{fs, path::Path};

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Timing {
    pub queue_ms: u64,
    pub connection_ms: Option<u64>,
    pub dagger_session_ms: Option<u64>,
    pub network_checks_ms: Option<u64>,
    pub aws_start_to_ready_ms: Option<u64>,
    pub source_sync_ms: Option<u64>,
    pub source_uploaded_bytes: Option<u64>,
    /// Source bytes fetched from object storage by the worker.
    pub source_downloaded_bytes: Option<u64>,
    pub source_blob_hits: Option<u64>,
    pub source_blob_misses: Option<u64>,
    /// Raw bytes of unique source blobs reused from the worker cache.
    pub source_blob_reused_bytes: Option<u64>,
    /// The source was imported through the controller's stable mirror path.
    #[serde(default)]
    pub source_file_cache: bool,
    pub environment_ms: Option<u64>,
    pub execution_request_ms: Option<u64>,
    pub forced_execution: bool,
    pub export_ms: Option<u64>,
    pub total_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Attempt {
    pub job: String,
    pub attempt: u16,
    pub submitted_ms: u64,
    pub finished_ms: u64,
    pub platform: String,
    pub worker: Option<String>,
    pub provider: Option<Provider>,
    pub market: Option<Market>,
    pub outcome: Outcome,
    pub timing: Timing,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    Passed,
    ExitNonzero,
    Interrupted,
    Cancelled,
    Timeout,
    QueueDeadline,
    InfrastructureError,
}

#[derive(Serialize, Deserialize)]
pub struct Percentiles {
    pub samples: usize,
    pub p50_ms: Option<u64>,
    pub p95_ms: Option<u64>,
}

#[derive(Serialize, Deserialize)]
pub struct Stats {
    pub attempts: usize,
    pub completed: usize,
    pub spot_attempts: usize,
    pub interruptions: usize,
    pub interrupted_ms: u64,
    pub retried_attempts: usize,
    pub queue: Percentiles,
    pub connection: Percentiles,
    pub aws_start_to_ready: Percentiles,
    pub source_sync: Percentiles,
    pub environment: Percentiles,
    pub execution_request: Percentiles,
    pub export: Percentiles,
    pub total: Percentiles,
}

#[cfg(feature = "engine")]
pub(crate) fn append(root: &Path, attempt: &Attempt) -> Result<()> {
    let directory = root.join("history");
    fs::create_dir_all(&directory)?;
    let mut file = tempfile::NamedTempFile::new_in(&directory)?;
    serde_json::to_writer(file.as_file_mut(), attempt)?;
    file.persist_noclobber(directory.join(format!("{}-{}.json", attempt.job, attempt.attempt)))?;
    Ok(())
}

#[cfg(feature = "engine")]
pub(crate) fn attempts(root: &Path, since_ms: u64) -> Result<Vec<Attempt>> {
    let entries = match fs::read_dir(root.join("history")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    let mut attempts = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry
            .path()
            .extension()
            .is_some_and(|extension| extension == "json")
        {
            let attempt: Attempt = serde_json::from_reader(fs::File::open(entry.path())?)
                .context("reading attempt history")?;
            if attempt.finished_ms >= since_ms {
                attempts.push(attempt);
            }
        }
    }
    attempts.sort_by_key(|attempt| (attempt.finished_ms, attempt.attempt));
    Ok(attempts)
}

#[cfg(feature = "engine")]
fn percentiles(values: impl Iterator<Item = u64>) -> Percentiles {
    let mut values: Vec<u64> = values.collect();
    values.sort_unstable();
    let nearest = |percent: usize| {
        values
            .get((values.len() * percent).div_ceil(100).saturating_sub(1))
            .copied()
    };
    Percentiles {
        samples: values.len(),
        p50_ms: nearest(50),
        p95_ms: nearest(95),
    }
}

#[cfg(feature = "engine")]
impl Stats {
    pub(crate) fn from_attempts(attempts: &[Attempt]) -> Self {
        Self {
            attempts: attempts.len(),
            completed: attempts
                .iter()
                .filter(|a| matches!(a.outcome, Outcome::Passed | Outcome::ExitNonzero))
                .count(),
            spot_attempts: attempts
                .iter()
                .filter(|a| a.market == Some(Market::Spot))
                .count(),
            interruptions: attempts
                .iter()
                .filter(|a| a.outcome == Outcome::Interrupted)
                .count(),
            interrupted_ms: attempts
                .iter()
                .filter(|a| a.outcome == Outcome::Interrupted)
                .map(|a| a.timing.total_ms.saturating_sub(a.timing.queue_ms))
                .fold(0, u64::saturating_add),
            retried_attempts: attempts.iter().filter(|a| a.attempt > 1).count(),
            queue: percentiles(attempts.iter().map(|a| a.timing.queue_ms)),
            connection: percentiles(attempts.iter().filter_map(|a| a.timing.connection_ms)),
            aws_start_to_ready: percentiles(
                attempts
                    .iter()
                    .filter_map(|a| a.timing.aws_start_to_ready_ms),
            ),
            source_sync: percentiles(attempts.iter().filter_map(|a| a.timing.source_sync_ms)),
            environment: percentiles(attempts.iter().filter_map(|a| a.timing.environment_ms)),
            execution_request: percentiles(
                attempts
                    .iter()
                    .filter_map(|a| a.timing.execution_request_ms),
            ),
            export: percentiles(attempts.iter().filter_map(|a| a.timing.export_ms)),
            total: percentiles(attempts.iter().map(|a| a.timing.total_ms)),
        }
    }
}
