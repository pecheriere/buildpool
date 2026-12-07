use crate::{Job, RunOptions};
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
