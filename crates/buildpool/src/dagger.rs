use crate::egress::{Egress, JobEgress, RUN_PROXY_ENV};
use crate::source_files::SourceFiles;
use crate::storage::TransferAccess;
use crate::{
    ContainerSource, Job, JobResult, Output, Timing, Worker, isolation, queue::milliseconds,
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE};
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    num::NonZeroU16,
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
};

mod storage;

const PRIVATE_FILES: &[&str] = &["**/.git", "**/.env", "**/.env.*", "**/.aws", "**/.ssh"];
const BUILD_PROXY_SECRET: &str = "buildpool-egress-proxy";
const PROXY_ENV: &[&str] = &[
    "HTTP_PROXY",
    "http_proxy",
    "HTTPS_PROXY",
    "https_proxy",
    "ALL_PROXY",
    "all_proxy",
    "NO_PROXY",
    "no_proxy",
];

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
    client: SessionClient,
    process: Child,
    authorization: JobEgress,
}

pub(crate) struct SourceSettings<'a> {
    pub(crate) internal_paths: &'a [PathBuf],
    pub(crate) scoped_caches: &'a HashSet<String>,
    pub(crate) files: Option<&'a SourceFiles>,
    pub(crate) transfer: Option<&'a TransferAccess<'a>>,
}

#[derive(serde::Deserialize)]
struct ConnectParams {
    port: NonZeroU16,
    session_token: String,
}

#[derive(Clone)]
struct SessionClient {
    http: reqwest::Client,
    endpoint: String,
    authorization: HeaderValue,
}

#[derive(serde::Deserialize)]
struct QueryResponse {
    data: Option<Value>,
    errors: Option<Vec<QueryError>>,
}

#[derive(serde::Deserialize)]
struct QueryError {
    message: String,
}

impl SessionClient {
    fn new(connection: &ConnectParams) -> Result<Self> {
        ensure!(
            !connection.session_token.is_empty(),
            "Dagger returned an empty session token"
        );
        // The `dagger session` protocol uses the session token as the Basic
        // username, with an empty password and URL-safe Base64 encoding.
        let token = URL_SAFE.encode(format!("{}:", connection.session_token));
        let mut authorization = HeaderValue::from_str(&format!("Basic {token}"))?;
        authorization.set_sensitive(true);
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("creating Dagger session client")?;
        Ok(Self {
            http,
            endpoint: format!("http://127.0.0.1:{}/query", connection.port),
            authorization,
        })
    }

    async fn query<T: DeserializeOwned>(
        &self,
        query: &str,
        key: &str,
        variables: &Value,
    ) -> Result<T> {
        let response = self
            .http
            .post(&self.endpoint)
            .header(AUTHORIZATION, self.authorization.clone())
            .json(&json!({"query": query, "variables": variables}))
            .send()
            .await
            .context("sending Dagger query")?;
        let status = response.status();
        ensure!(
            !status.is_redirection(),
            "Dagger returned an unexpected redirect ({status})"
        );
        let response: QueryResponse = response
            .json()
            .await
            .with_context(|| format!("reading Dagger response ({status})"))?;
        if let Some(errors) = response.errors {
            if let Some(error) = errors.first() {
                bail!("Dagger query failed: {}", error.message);
            }
            bail!("Dagger query returned an empty errors list ({status})");
        }
        ensure!(status.is_success(), "Dagger query failed ({status})");
        let data = response.data.context("Dagger returned no data")?;
        let value = data
            .pointer(key)
            .with_context(|| format!("Dagger returned no data at {key}"))?;
        Ok(serde_json::from_value(value.clone())?)
    }

    async fn import_source(
        &self,
        path: &Path,
        excludes: &[String],
        fields: &str,
        refresh: bool,
    ) -> Result<ImportedSource> {
        self.query(
            &format!(
                "{{ host {{ directory(path: {}, exclude: {}, gitignore: true, noCache: {refresh}) {{ {fields} }} }} }}",
                json!(path.to_str().context("source path must be UTF-8")?),
                json!(excludes),
            ),
            "/host/directory",
            &Value::Null,
        )
        .await
    }
}

impl Session {
    pub(crate) async fn open(
        dagger: &Path,
        worker: &Worker,
        source: &Path,
        job_id: &str,
        attempt: u16,
        authorization: JobEgress,
        stable_state: Option<PathBuf>,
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
            RUN_PROXY_ENV,
        ] {
            command.env_remove(name);
        }
        if let Some(engine) = &worker.engine {
            command
                .env("DAGGER_ENGINE", engine)
                .env("_EXPERIMENTAL_DAGGER_RUNNER_HOST", engine);
        }
        if let Some(proxy) = &authorization.run {
            command.env(RUN_PROXY_ENV, proxy.url());
        }
        if let Some(state) = stable_state {
            command.env("XDG_STATE_HOME", state);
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
        let client = SessionClient::new(&connection)?;

        let session = Self {
            client,
            process,
            authorization,
        };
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
        self.query_variables(query, key, &Value::Null).await
    }

    async fn query_variables<T: DeserializeOwned>(
        &self,
        query: &str,
        key: &str,
        variables: &Value,
    ) -> Result<T> {
        self.client
            .query(query, key, variables)
            .await
            .map_err(|error| anyhow::anyhow!(self.authorization.redact(format!("{error:#}"))))
    }

    pub(crate) async fn probe_isolation(&self, worker: &Worker) -> Result<()> {
        let reply = self.probe(worker, &["sh", "-c", isolation::SCRIPT]).await?;
        isolation::verify(&reply)
    }

    pub(crate) async fn probe_proxy(&self, worker: &Worker, egress: &Egress) -> Result<()> {
        let reply = self
            .probe(
                worker,
                &["wget", "-q", "-T", "2", "-O", "-", egress.attest_url()],
            )
            .await
            .context("attesting worker egress proxy")?;
        egress.verify_fingerprint(&reply)
    }

    async fn probe(&self, worker: &Worker, command: &[&str]) -> Result<String> {
        let run = tempfile::Builder::new().prefix("isolation-").tempdir()?;
        let nonce = run
            .path()
            .file_name()
            .and_then(|name| name.to_str())
            .context("creating isolation probe nonce")?;
        let query = format!(
            "{{ container(platform: {}) {{ from(address: {}) {{ \
             withEnvVariable(name: \"BUILDPOOL_ISOLATION_PROBE\", value: {}) {{ \
             withExec(args: {}, expect: ANY) {{ id exitCode stdout stderr }} }} }} }} }}",
            json!(worker.platform),
            json!(isolation::IMAGE),
            json!(nonce),
            json!(command),
        );
        let result: ExecResult = self
            .query(&query, "/container/from/withEnvVariable/withExec")
            .await
            .context("running worker network probe")?;
        ensure!(
            result.exit_code == 0 && result.stderr.is_empty(),
            "worker network probe did not complete cleanly"
        );
        Ok(result.stdout)
    }

    async fn build_secret_args(&self) -> Result<String> {
        let (secret_ids, policy) = if let Some(proxy) = &self.authorization.build {
            let id: String = self
                .query_variables(
                    "query($proxy: String!, $name: String!) { setSecret(name: $name, plaintext: $proxy) { id } }",
                    "/setSecret/id",
                    &json!({"proxy": proxy.url(), "name": BUILD_PROXY_SECRET}),
                )
                .await
                .context("registering the worker proxy secret")?;
            (vec![id], proxy.cache_key.as_str())
        } else {
            (Vec::new(), "none")
        };
        Ok(format!(
            "secrets: {}, buildArgs: [{{name: \"BUILDPOOL_EGRESS_POLICY\", value: {}}}]",
            json!(secret_ids),
            json!(policy)
        ))
    }

    async fn import_source(
        &self,
        job: &Job,
        worker: &Worker,
        excludes: &[String],
        fields: &'static str,
        settings: &SourceSettings<'_>,
    ) -> Result<(ImportedSource, bool)> {
        if let Some(cache) = settings.files {
            let client = self.client.clone();
            let mirror_excludes = excludes.to_vec();
            match cache
                .import(
                    &worker.name,
                    &job.source,
                    settings.internal_paths,
                    job.exclude.clone(),
                    move |path| async move {
                        // A digest forces the import to finish while the
                        // source mirror is still held by this attempt.
                        client
                            .import_source(&path, &mirror_excludes, "id digest", true)
                            .await
                    },
                )
                .await
            {
                Ok(Some(imported)) => return Ok((imported, true)),
                Ok(None) => {}
                Err(error) => eprintln!(
                    "buildpool: source file cache import failed: {}",
                    self.authorization.redact(format!("{error:#}"))
                ),
            }
        }
        self.client
            .import_source(&job.source, excludes, fields, false)
            .await
            .map(|imported| (imported, false))
            .map_err(|error| anyhow::anyhow!(self.authorization.redact(format!("{error:#}"))))
    }

    pub(crate) async fn execute(
        &self,
        job: &Job,
        worker: &Worker,
        slot: u16,
        timing: &mut Timing,
        settings: SourceSettings<'_>,
    ) -> Result<JobResult> {
        let mut excludes = job.exclude.clone();
        excludes.extend([
            ".buildpool-state".into(),
            ".buildpool-out".into(),
            "**/.buildpool-export-*".into(),
        ]);
        excludes.extend(private_files(&job.source, settings.internal_paths)?);
        let fields = if job
            .caches
            .keys()
            .any(|name| settings.scoped_caches.contains(name))
        {
            "id digest"
        } else {
            "id"
        };
        let sync = Instant::now();
        let source = if let Some(access) = settings.transfer {
            self.download_source(worker, access, &excludes, fields, timing)
                .await
                .map(|source| (source, false))
        } else {
            self.import_source(job, worker, &excludes, fields, &settings)
                .await
        };
        timing.source_sync_ms = Some(milliseconds(sync.elapsed()));
        let (source, reused_source_path) = source?;
        timing.source_file_cache = reused_source_path;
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
                let args = self.build_secret_args().await?;
                let container = self.query(
                    &format!("{{ host {{ directory(path: {}, exclude: {}) {{ dockerBuild({args}) {{ sync }} }} }} }}",
                        json!(path.to_str().context("Docker context path must be UTF-8")?), json!(private_files(path, settings.internal_paths)?)),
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
        if self.authorization.build.is_some() {
            // Dagger retains Docker build secret mounts on the returned container.
            operations.push_str(&format!(
                " withoutMount(path: {}) {{",
                json!(format!("/run/secrets/{BUILD_PROXY_SECRET}"))
            ));
            pointer.push_str("/withoutMount");
            depth += 1;
        }
        for name in PROXY_ENV {
            operations.push_str(&format!(
                " withoutEnvVariable(name: {}) {{ withoutSecretVariable(name: {}) {{",
                json!(name),
                json!(name)
            ));
            pointer.push_str("/withoutEnvVariable/withoutSecretVariable");
            depth += 2;
        }
        operations.push_str(&format!(" withDirectory(path: \"/workspace\", source: {}) {{ withWorkdir(path: \"/workspace\") {{", json!(source.id)));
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
        if let Some(proxy) = &self.authorization.run {
            let id: String = self
                .query(
                    &format!(
                        "{{ secret(uri: {}, cacheKey: {}) {{ id }} }}",
                        json!(format!("env://{RUN_PROXY_ENV}")),
                        json!(proxy.cache_key)
                    ),
                    "/secret/id",
                )
                .await
                .context("registering the runtime proxy secret")?;
            for variable in ["HTTPS_PROXY", "https_proxy"] {
                operations.push_str(&format!(
                    " withSecretVariable(name: {}, secret: {}) {{",
                    json!(variable),
                    json!(id),
                ));
                pointer.push_str("/withSecretVariable");
                depth += 1;
            }
        }
        for (name, path) in &job.caches {
            let storage_identity = settings.transfer.map(TransferAccess::cache_identity);
            let source_identity =
                storage_identity.map_or_else(|| json!(job.source), |key| json!(["s3", key]));
            let (prefix, identity) = if settings.scoped_caches.contains(name) {
                // Dagger can reuse old mtimes for a restored tree. Keep build
                // state for other source contents out of this cache volume.
                let digest = source
                    .digest
                    .as_deref()
                    .filter(|digest| !digest.is_empty())
                    .context("Dagger returned no digest for the imported source")?;
                (
                    "buildpool-source",
                    json!([source_identity, worker.platform, name, path, digest]),
                )
            } else {
                (
                    "buildpool-worktree",
                    json!([source_identity, worker.platform, name]),
                )
            };
            let digest = Sha256::digest(serde_json::to_vec(&identity)?);
            let key = format!("{prefix}-{digest:x}");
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
        let result = self.query(&operations, &pointer).await;
        timing.execution_request_ms = Some(milliseconds(execution.elapsed()));
        let result: ExecResult = result?;
        if result.exit_code == 0 {
            let export = Instant::now();
            let outcome = if let Some(output) = &job.output {
                Some(self.export(&result.id, output).await)
            } else if let Some(access) = settings.transfer
                && let Some(output) = access.output
            {
                Some(self.upload_output(worker, access, &result.id, output).await)
            } else {
                None
            };
            if let Some(outcome) = outcome {
                timing.export_ms = Some(milliseconds(export.elapsed()));
                outcome.context(OutputExportFailed)?;
            }
        }
        Ok(JobResult {
            worker: worker.name.clone(),
            slot,
            exit_code: result.exit_code,
            stdout: self.authorization.redact(result.stdout),
            stderr: self.authorization.redact(result.stderr),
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
        self.require_output(container, &source).await?;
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

    async fn require_output(&self, container: &str, source: &Path) -> Result<()> {
        let exists: bool = self.query(&format!(
            "{{ loadContainerFromID(id: {}) {{ exists(path: {}, expectedType: REGULAR_TYPE, doNotFollowSymlinks: true) }} }}",
            json!(container), json!(source),
        ), "/loadContainerFromID/exists").await?;
        ensure!(
            exists,
            "output is missing or is not a regular file: {}",
            source.display()
        );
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

#[derive(Debug)]
pub(crate) struct OutputExportFailed;

impl std::fmt::Display for OutputExportFailed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("exporting output after command completion")
    }
}

impl std::error::Error for OutputExportFailed {}

#[derive(serde::Deserialize)]
struct ImportedSource {
    id: String,
    digest: Option<String>,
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
        validate_output_path(job, &output.path)?;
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

pub(crate) fn validate_output_path(job: &Job, path: &Path) -> Result<()> {
    ensure!(
        !path.as_os_str().is_empty()
            && path
                .components()
                .all(|item| matches!(item, Component::Normal(_))),
        "output must be a path relative to the source directory",
    );
    let source = Path::new("/workspace").join(path);
    ensure!(
        job.caches.values().all(|cache| !source.starts_with(cache)),
        "output cannot be inside a mutable cache mount"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, response::IntoResponse, routing::post};
    use reqwest::{
        StatusCode,
        header::{HeaderMap, LOCATION},
    };

    #[tokio::test]
    async fn session_http_matches_dagger_wire_format_and_keeps_errors() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = NonZeroU16::new(listener.local_addr().unwrap().port()).unwrap();
        let app = Router::new().route(
            "/query",
            post(|headers: HeaderMap, Json(body): Json<Value>| async move {
                assert_eq!(headers[AUTHORIZATION], "Basic dGVzdC10b2tlbjo=");
                assert_eq!(body.get("variables"), Some(&Value::Null));
                match body["query"].as_str().unwrap() {
                    "{ result }" => Json(json!({"data": {"result": "ok"}})).into_response(),
                    "{ failed }" => Json(json!({"data": {"failed": null}, "errors": [
                        {"message": "engine error"}
                    ]}))
                    .into_response(),
                    "{ redirect }" => {
                        (StatusCode::TEMPORARY_REDIRECT, [(LOCATION, "/other")]).into_response()
                    }
                    _ => panic!("unexpected query"),
                }
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = SessionClient::new(&ConnectParams {
            port,
            session_token: "test-token".into(),
        })
        .unwrap();
        let result: String = client
            .query("{ result }", "/result", &Value::Null)
            .await
            .unwrap();
        assert_eq!(result, "ok");
        let graphql = client
            .query::<Value>("{ failed }", "/failed", &Value::Null)
            .await
            .unwrap_err();
        assert_eq!(graphql.to_string(), "Dagger query failed: engine error");
        let redirect = client
            .query::<Value>("{ redirect }", "/redirect", &Value::Null)
            .await
            .unwrap_err();
        assert!(redirect.to_string().contains("unexpected redirect"));
        server.abort();
    }
}
