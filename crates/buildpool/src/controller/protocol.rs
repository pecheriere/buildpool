use crate::{Attempt, Job, RunOptions};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::num::NonZeroUsize;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Submission {
    pub job: Job,
    #[serde(default)]
    pub options: RunOptions,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobView {
    pub id: i64,
    pub status: String,
    pub config_version: i64,
    pub submitted_ms: i64,
    pub started_ms: Option<i64>,
    pub finished_ms: Option<i64>,
    pub worker: Option<String>,
    pub slot: Option<u16>,
    pub error: Option<String>,
}

impl JobView {
    pub fn is_terminal(&self) -> bool {
        matches!(
            self.status.as_str(),
            "succeeded" | "failed" | "cancelled" | "interrupted"
        )
    }
}

/// A snapshot of a job's wall time and the attempt timings recorded so far.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobTimings {
    pub job: JobView,
    pub observed_ms: i64,
    pub elapsed_ms: Option<u64>,
    pub first_start_wait_ms: Option<u64>,
    pub controller_queue_ms: Option<u64>,
    pub admission_ms: Option<u64>,
    pub after_first_start_ms: Option<u64>,
    pub attempts: Vec<JobAttemptTimings>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobAttemptTimings {
    #[serde(flatten)]
    pub attempt: Attempt,
    /// Queue and admission time outside the selected connection. Includes any controller wait.
    pub before_connection_ms: Option<u64>,
    /// Attempt wall time outside the recorded wait, sync, setup, command, and export spans.
    pub unattributed_ms: Option<u64>,
}

impl From<Attempt> for JobAttemptTimings {
    fn from(attempt: Attempt) -> Self {
        let timing = &attempt.timing;
        let before_connection_ms = timing
            .connection_ms
            .and_then(|connection| timing.queue_ms.checked_sub(connection));
        let unattributed_ms = timing
            .total_ms
            .checked_sub(timing.queue_ms)
            .and_then(|time| {
                [
                    timing.source_sync_ms,
                    timing.environment_ms,
                    timing.execution_request_ms,
                    timing.export_ms,
                ]
                .into_iter()
                .flatten()
                .try_fold(time, u64::checked_sub)
            });
        Self {
            attempt,
            before_connection_ms,
            unattributed_ms,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct JobEvent {
    pub id: i64,
    pub at_ms: i64,
    pub kind: String,
    pub data: Value,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControllerConfig {
    pub version: i64,
    pub toml: String,
}

/// The controller-wide limit on jobs being scheduled or executed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControllerCapacity {
    pub max_in_flight: NonZeroUsize,
}
