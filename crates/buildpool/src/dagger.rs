use crate::{ContainerSource, Job, JobResult, Output, Timing, Worker, queue::milliseconds};
use anyhow::{Context, Result, ensure};
use dagger_sdk::{
    Config,
    core::{
        connect_params::ConnectParams,
        graphql_client::{DefaultGraphQLClient, GraphQLClient},
    },
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Instant,
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
};

const PRIVATE_FILES: &[&str] = &["**/.git", "**/.env", "**/.env.*", "**/.aws", "**/.ssh"];

fn private_files(root: &Path, internal_paths: &[PathBuf]) -> Result<Vec<String>> {
    let mut excludes: Vec<String> = PRIVATE_FILES
        .iter()
        .map(|item| (*item).to_owned())
        .collect();
    for file in internal_paths {
        if let Ok(relative) = file.strip_prefix(root) {
            let relative = relative
                .to_str()
                .context("controller state path inside the source must be UTF-8")?;
            let mut literal = String::new();
            if relative.starts_with('!') {
                literal.push('\\');
            }
            for character in relative.chars() {
                if matches!(character, '*' | '?' | '[' | ']' | '\\') {
                    literal.push('\\');
                }
                literal.push(character);
            }
            excludes.push(literal);
        }
    }
    Ok(excludes)
}

pub(crate) struct Session {
    client: DefaultGraphQLClient,
    process: Child,
}

impl Session {
    pub(crate) async fn open(
        dagger: &Path,
        worker: &Worker,
        source: &Path,
        job_id: &str,
        attempt: u16,
    ) -> Result<Self> {
        let mut command = Command::new(dagger);
        command.args(["session", "--workdir"]).arg(source);
        command
            .arg("--label")
            .arg(format!("buildpool.job:{job_id}"))
            .arg("--label")
            .arg(format!("buildpool.attempt:{attempt}"));
        for name in [
            "DAGGER_ENGINE",
            "_EXPERIMENTAL_DAGGER_RUNNER_HOST",
            "DAGGER_SESSION_PORT",
            "DAGGER_SESSION_TOKEN",
        ] {
            command.env_remove(name);
        }
        if let Some(engine) = &worker.engine {
            command
                .env("DAGGER_ENGINE", engine)
                .env("_EXPERIMENTAL_DAGGER_RUNNER_HOST", engine);
        }
        let mut process = command
            .env("DAGGER_NO_NAG", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("starting {}", dagger.display()))?;
        let mut stdout = BufReader::new(
            process
                .stdout
                .take()
                .context("opening Dagger session stdout")?,
        );
        let mut line = String::new();
        ensure!(
            stdout.read_line(&mut line).await? != 0,
            "Dagger stopped before opening a session"
        );
        let connection: ConnectParams =
            serde_json::from_str(&line).context("reading Dagger session connection parameters")?;
        // Dagger writes the connection parameters once and keeps the session
        // alive until stdin closes. Retain its stdout pipe for that lifetime.
        process.stdout = Some(stdout.into_inner());
        let client = DefaultGraphQLClient::new(&connection, &Config::default());

        let session = Self { client, process };
        let actual: String = session
            .query("{ defaultPlatform }", "/defaultPlatform")
            .await?;
        ensure!(
            actual == worker.platform,
            "configured platform {} differs from engine platform {actual}",
            worker.platform
        );
        Ok(session)
    }

    async fn query<T: DeserializeOwned>(&self, query: &str, key: &str) -> Result<T> {
        let payload = self
            .client
            .query(query)
            .await?
            .context("Dagger returned no data")?;
        let value = payload
            .pointer(key)
            .with_context(|| format!("Dagger returned no data at {key}"))?;
        Ok(serde_json::from_value(value.clone())?)
    }

    pub(crate) async fn execute(
        &self,
        job: &Job,
        worker: &Worker,
        slot: u16,
        timing: &mut Timing,
        internal_paths: &[PathBuf],
    ) -> Result<JobResult> {
        let mut excludes = job.exclude.clone();
        excludes.extend([
            ".buildpool-state".into(),
            ".buildpool-out".into(),
            "**/.buildpool-export-*".into(),
        ]);
        excludes.extend(private_files(&job.source, internal_paths)?);
        let sync = Instant::now();
        let source = self
            .query(
                &format!(
                    "{{ host {{ directory(path: {}, exclude: {}, gitignore: true) {{ id }} }} }}",
                    json!(job.source.to_str().context("source path must be UTF-8")?),
                    json!(excludes),
                ),
                "/host/directory/id",
            )
            .await;
        timing.source_sync_ms = Some(milliseconds(sync.elapsed()));
        let source: String = source?;
        let (mut operations, mut pointer, mut depth) = match &job.container {
            ContainerSource::Image(image) => (
                format!(
                    "{{ container(platform: {}) {{ from(address: {}) {{",
                    json!(worker.platform),
                    json!(image)
                ),
                String::from("/container/from"),
                3,
            ),
            ContainerSource::DockerContext(path) => {
                let prepare = Instant::now();
                let container = self.query(
                    &format!("{{ host {{ directory(path: {}, exclude: {}) {{ dockerBuild {{ sync }} }} }} }}",
                        json!(path.to_str().context("Docker context path must be UTF-8")?), json!(private_files(path, internal_paths)?)),
                    "/host/directory/dockerBuild/sync",
                ).await;
                timing.environment_ms = Some(milliseconds(prepare.elapsed()));
                let container: String = container?;
                (
                    format!("{{ loadContainerFromID(id: {}) {{", json!(container)),
                    String::from("/loadContainerFromID"),
                    2,
                )
            }
        };
        operations.push_str(&format!(" withDirectory(path: \"/workspace\", source: {}) {{ withWorkdir(path: \"/workspace\") {{", json!(source)));
        pointer.push_str("/withDirectory/withWorkdir");
        depth += 2;
        for (name, value) in &job.env {
            operations.push_str(&format!(
                " withEnvVariable(name: {}, value: {}) {{",
                json!(name),
                json!(value)
            ));
            pointer.push_str("/withEnvVariable");
            depth += 1;
        }
        for (name, path) in &job.caches {
            let identity = json!([job.source, worker.platform, name]);
            let digest = Sha256::digest(serde_json::to_vec(&identity)?);
            let key = format!("buildpool-worktree-{digest:x}");
            let id: String = self
                .query(
                    &format!("{{ cacheVolume(key: {}) {{ id }} }}", json!(key)),
                    "/cacheVolume/id",
                )
                .await?;
            operations.push_str(&format!(
                " withMountedCache(path: {}, cache: {}, sharing: LOCKED) {{",
                json!(path),
                json!(id),
            ));
            pointer.push_str("/withMountedCache");
            depth += 1;
        }
        if job.fresh {
            let nonce = tempfile::Builder::new().prefix("buildpool-").tempdir()?;
            operations.push_str(&format!(
                " withEnvVariable(name: \"BUILDPOOL_CACHE_BUST\", value: {}) {{",
                json!(nonce.path().file_name().and_then(|part| part.to_str())),
            ));
            pointer.push_str("/withEnvVariable");
            depth += 1;
        }
        operations.push_str(&format!(
            " withExec(args: {}, expect: ANY) {{ id exitCode stdout stderr }}",
            json!(job.argv),
        ));
        operations.push_str(&"}".repeat(depth));
        pointer.push_str("/withExec");

        let execution = Instant::now();
        let value = self.query(&operations, &pointer).await;
        timing.execution_request_ms = Some(milliseconds(execution.elapsed()));
        let value: Value = value?;
        let result: ExecResult = serde_json::from_value(value)?;
        if result.exit_code == 0
            && let Some(output) = &job.output
        {
            let export = Instant::now();
            let outcome = self.export(&result.id, output).await;
            timing.export_ms = Some(milliseconds(export.elapsed()));
            outcome?;
        }
        Ok(JobResult {
            worker: worker.name.clone(),
            slot,
            exit_code: result.exit_code,
            stdout: result.stdout,
            stderr: result.stderr,
            attempts: 1,
            wall_ms: 0,
            timing: Timing::default(),
        })
    }

    async fn export(&self, container: &str, output: &Output) -> Result<()> {
        let source = Path::new("/workspace").join(&output.path);
        let path = output
            .destination
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        let parent = path
            .canonicalize()
            .context("resolving output destination directory")?;
        let stage = tempfile::Builder::new()
            .prefix(".buildpool-export-")
            .tempdir_in(&parent)?;
        let file = stage.path().join("output");
        let exists: bool = self.query(&format!(
            "{{ loadContainerFromID(id: {}) {{ exists(path: {}, expectedType: REGULAR_TYPE, doNotFollowSymlinks: true) }} }}",
            json!(container), json!(source),
        ), "/loadContainerFromID/exists").await?;
        ensure!(
            exists,
            "output is missing or is not a regular file: {}",
            output.path.display()
        );
        let _: String = self
            .query(
                &format!(
                    "{{ loadContainerFromID(id: {}) {{ file(path: {}) {{ export(path: {}) }} }} }}",
                    json!(container),
                    json!(source),
                    json!(file),
                ),
                "/loadContainerFromID/file/export",
            )
            .await?;
        ensure!(
            file.symlink_metadata()?.is_file(),
            "exported output is not a regular file"
        );
        let destination = parent.join(
            output
                .destination
                .file_name()
                .context("expected an output file name")?,
        );
        std::fs::hard_link(&file, &destination)
            .with_context(|| format!("writing new output file {}", destination.display()))?;
        Ok(())
    }

    pub(crate) async fn shutdown(mut self) -> Result<()> {
        // EOF asks Dagger to close its session before the caller frees the slot.
        self.process.stdin.take();
        let status = self.process.wait().await?;
        ensure!(status.success(), "Dagger session ended with {status}");
        Ok(())
    }
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExecResult {
    id: String,
    exit_code: u8,
    stdout: String,
    stderr: String,
}

pub(crate) fn validate_paths(job: &Job) -> Result<()> {
    for path in job.caches.values() {
        ensure!(
            path.is_absolute()
                && path.components().count() > 1
                && !path
                    .components()
                    .any(|component| component == Component::ParentDir)
                && path != Path::new("/workspace"),
            "invalid cache mount: {}",
            path.display(),
        );
        ensure!(
            job.caches
                .values()
                .filter(|other| other.starts_with(path))
                .count()
                == 1,
            "overlapping cache mount: {}",
            path.display()
        );
    }
    if let Some(output) = &job.output {
        ensure!(
            !output.path.as_os_str().is_empty()
                && output
                    .path
                    .components()
                    .all(|item| matches!(item, Component::Normal(_))),
            "output must be a path relative to the source directory",
        );
        let source = Path::new("/workspace").join(&output.path);
        ensure!(
            job.caches.values().all(|cache| !source.starts_with(cache)),
            "output cannot be inside a mutable cache mount"
        );
        match output.destination.symlink_metadata() {
            Ok(_) => anyhow::bail!(
                "output destination already exists: {}",
                output.destination.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).context("checking output destination"),
        }
    }
    Ok(())
}
