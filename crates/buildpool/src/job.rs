use crate::{Provider, Timing};
use std::{collections::BTreeMap, path::PathBuf, time::Duration};

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Job {
    pub source: PathBuf,
    pub container: ContainerSource,
    pub argv: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub exclude: Vec<String>,
    pub caches: BTreeMap<String, PathBuf>,
    pub output: Option<Output>,
    pub fresh: bool,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "kebab-case")]
pub enum ContainerSource {
    Image(String),
    DockerContext(PathBuf),
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Output {
    pub path: PathBuf,
    pub destination: PathBuf,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct JobResult {
    pub worker: String,
    pub slot: u16,
    pub exit_code: u8,
    pub stdout: String,
    pub stderr: String,
    pub attempts: u16,
    pub wall_ms: u64,
    pub timing: Timing,
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RunOptions {
    pub platform: Option<String>,
    pub provider: Option<Provider>,
    pub wait_for_slot: Duration,
    pub timeout: Duration,
    /// Opts the command into Spot placement and sets the interruption retry limit.
    pub spot_retries: Option<u8>,
}

impl Default for RunOptions {
    fn default() -> Self {
        Self {
            platform: None,
            provider: None,
            wait_for_slot: Duration::from_secs(180),
            timeout: Duration::from_secs(30 * 60),
            spot_retries: None,
        }
    }
}
