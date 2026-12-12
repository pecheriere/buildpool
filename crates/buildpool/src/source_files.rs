pub(crate) mod filters;

use anyhow::{Context, Result};
use std::{
    array,
    future::Future,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tempfile::TempDir;
use tokio::{process::Command, sync::Mutex as AsyncMutex};

const MIRROR_LANES: usize = 8;
const MAX_MIRROR_BYTES: u64 = 128 * 1024 * 1024;
const PREPARE_TIMEOUT: Duration = Duration::from_secs(45);

/// Give each engine a stable host path for its existing incremental file sync.
/// The rsync check uses file contents because identical worktrees can have
/// different timestamps, and a modified checkout can retain an old timestamp.
pub(crate) struct SourceFiles {
    root: Arc<TempDir>,
    path: PathBuf,
    lanes: [Arc<AsyncMutex<Option<TempDir>>>; MIRROR_LANES],
}

impl SourceFiles {
    pub(crate) fn new(workspace: &Path) -> Result<Self> {
        let directory = tempfile::Builder::new()
            .prefix("buildpool-source-")
            .tempdir()
            .context("creating the private source file cache")?;
        let path = directory.path().canonicalize()?;
        anyhow::ensure!(
            !path.starts_with(workspace),
            "source file cache needs a temporary directory outside the controller workspace"
        );
        Ok(Self {
            path,
            root: Arc::new(directory),
            lanes: array::from_fn(|_| Arc::default()),
        })
    }

    pub(crate) fn client_state(&self) -> PathBuf {
        self.path.join("dagger-state")
    }

    pub(crate) async fn import<T, F, Fut>(
        &self,
        worker: &str,
        source: &Path,
        internal_paths: &[PathBuf],
        excludes: Vec<String>,
        import: F,
    ) -> Result<Option<T>>
    where
        T: Send + 'static,
        F: FnOnce(PathBuf) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T>> + Send + 'static,
    {
        let root = self.root.clone();
        if self.path.starts_with(source)
            || source.starts_with(&self.path)
            || internal_paths.iter().any(|path| path.starts_with(source))
        {
            return Ok(None);
        }
        let mut hasher = DefaultHasher::new();
        worker.hash(&mut hasher);
        let lane = usize::try_from(hasher.finish() % MIRROR_LANES as u64)?;
        let Ok(mut guard) = self.lanes[lane].clone().try_lock_owned() else {
            return Ok(None);
        };
        let source = source.to_path_buf();
        let path = self.path.clone();

        // A cancelled attempt can drop the waiter while rsync or Dagger still
        // uses the mirror. Keep its guard and private directory alive until
        // the import returns an immutable Dagger directory.
        tokio::spawn(async move {
            let _root = root;
            if guard.is_none() {
                *guard = Some(
                    tempfile::Builder::new()
                        .prefix("mirror-")
                        .tempdir_in(path)?,
                );
            }
            let destination = guard
                .as_ref()
                .context("opening the source mirror")?
                .path()
                .to_owned();
            let result = tokio::time::timeout(PREPARE_TIMEOUT, async {
                if !refresh(source, &destination, excludes).await? {
                    return Ok(None);
                }
                import(destination).await.map(Some)
            })
            .await
            .context("source file cache preparation timed out")
            .flatten();
            if result.is_err() {
                // A failed filesync may still be finishing on the engine.
                // Never give it a path that another attempt can populate.
                *guard = None;
            }
            result
        })
        .await
        .context("joining source file cache import")?
    }
}

async fn refresh(source: PathBuf, destination: &Path, excludes: Vec<String>) -> Result<bool> {
    let filter_source = source.clone();
    let Some(rules) =
        tokio::task::spawn_blocking(move || filters::rules(&filter_source, &excludes))
            .await
            .context("joining source filter preparation")??
    else {
        return Ok(false);
    };
    let mut contents = source.as_os_str().to_os_string();
    contents.push("/");
    let command = |options: &[&str]| {
        let mut command = Command::new("rsync");
        command
            .args([
                "--recursive",
                "--links",
                "--hard-links",
                "--perms",
                "--timeout=15",
            ])
            .args(options)
            .args(rules.iter().map(|rule| format!("--exclude={rule}")))
            .arg("--")
            .arg(&contents)
            .arg(destination)
            .env("LC_ALL", "C")
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        command
    };
    let inventory = command(&["--dry-run", "--stats"])
        .output()
        .await
        .context("measuring source mirror size")?;
    anyhow::ensure!(
        inventory.status.success(),
        "rsync exited with {}",
        inventory.status
    );
    let bytes = std::str::from_utf8(&inventory.stdout)?
        .lines()
        .find_map(|line| line.strip_prefix("Total file size: "))
        .and_then(|size| size.split_whitespace().next())
        .context("reading source mirror size")?
        .replace(',', "")
        .parse::<u64>()?;
    if bytes > MAX_MIRROR_BYTES {
        return Ok(false);
    }
    let status = command(&["--checksum", "--delete", "--delete-excluded"])
        .stdout(Stdio::null())
        .status()
        .await
        .context("running rsync")?;
    anyhow::ensure!(status.success(), "rsync exited with {status}");
    Ok(true)
}
