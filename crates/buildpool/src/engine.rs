use crate::aws::{Aws, InstanceState, Tunnel};
use crate::dagger::{self, Session};
use crate::egress::{Egress, JobEgress};
use crate::fleet::{self, Candidate, Target};
use crate::queue::{Request, Ticket, milliseconds, now_ms};
use crate::slots::{Slot, Slots};
use crate::{
    Attempt, AwsConfig, Config, ContainerSource, Job, JobResult, Market, Network, Outcome,
    Provider, RunOptions, Stats, Timing, Worker, controller, history,
};
use anyhow::{Context, Result, bail, ensure};
use futures::{StreamExt, stream};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    sync::OnceCell,
    time::{Instant, sleep, sleep_until, timeout},
};
use tokio_util::sync::CancellationToken;

const STATIC_CONNECTION_TIMEOUT: Duration = Duration::from_secs(12);
const MANAGED_CONNECTION_TIMEOUT: Duration = Duration::from_secs(25);
// The isolation probes have a bounded, spaced retry for rate-limited rejects.
const NETWORK_ADMISSION_TIMEOUT: Duration = Duration::from_secs(30);

pub struct Pool {
    config: Config,
    egress: Option<Egress>,
    slots: Slots,
    dagger: PathBuf,
    aws: OnceCell<Aws>,
}

struct Connected {
    session: Session,
    _tunnel: Option<Tunnel>,
    slot: Slot,
    target: Option<Target>,
    connection_ms: u64,
}

impl Pool {
    pub fn new(config: Config, state: &Path, dagger: PathBuf) -> Result<Self> {
        config.validate()?;
        Ok(Self {
            config,
            egress: None,
            slots: Slots::open(state)?,
            dagger,
            aws: OnceCell::new(),
        })
    }

    /// Load worker settings and the optional egress signer from a config file.
    pub fn from_config_file(path: &Path, state: &Path, dagger: PathBuf) -> Result<Self> {
        let contents =
            std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let (config, egress) =
            runtime_config(&contents).with_context(|| format!("validating {}", path.display()))?;
        let mut pool = Self::new(config, state, dagger)?;
        pool.egress = egress;
        Ok(pool)
    }

    pub(crate) fn managed(
        contents: &str,
        database: controller::Database,
        dagger: PathBuf,
        workspace_root: &Path,
    ) -> Result<Self> {
        let (config, egress) = runtime_config(contents)?;
        if let Some(signer) = &egress {
            signer.ensure_key_outside(workspace_root)?;
        }
        Ok(Self {
            config,
            egress,
            slots: Slots::Sqlite(database),
            dagger,
            aws: OnceCell::new(),
        })
    }

    pub fn workers(&self) -> &[Worker] {
        &self.config.workers
    }

    async fn aws(&self, config: &AwsConfig) -> &Aws {
        self.aws.get_or_init(|| Aws::connect(config)).await
    }

    /// Take one controller observation and apply any needed capacity changes.
    /// Run periodically for idle release even when no jobs are being submitted.
    pub async fn reconcile(&self) -> Result<Vec<Worker>> {
        Ok(self
            .cloud_candidates()
            .await?
            .into_iter()
            .map(|candidate| candidate.worker)
            .collect())
    }

    async fn cloud_candidates(&self) -> Result<Vec<Candidate>> {
        let Some(config) = &self.config.aws else {
            return Ok(Vec::new());
        };
        let inventory = fleet::refresh(config, self.aws(config).await, &self.slots).await?;
        Ok(inventory.candidates)
    }

    pub fn history(&self, since: Duration) -> Result<Vec<Attempt>> {
        let since_ms = now_ms().saturating_sub(milliseconds(since));
        match &self.slots {
            Slots::Files(dir) => history::attempts(dir, since_ms),
            Slots::Sqlite(database) => database.history(since_ms),
        }
    }

    pub fn stats(&self, since: Duration) -> Result<Stats> {
        Ok(Stats::from_attempts(&self.history(since)?))
    }

    pub(crate) fn prepare(&self, job: &mut Job, options: &RunOptions) -> Result<()> {
        ensure!(
            !job.argv.is_empty() && !job.argv[0].is_empty(),
            "a command is required"
        );
        match &mut job.container {
            ContainerSource::Image(image) => {
                ensure!(!image.is_empty(), "a container image is required")
            }
            ContainerSource::DockerContext(path) => {
                *path = path
                    .canonicalize()
                    .context("resolving Docker build context")?;
                ensure!(
                    path.join("Dockerfile").is_file(),
                    "no Dockerfile in {}",
                    path.display()
                );
            }
        }
        ensure!(
            !options.timeout.is_zero(),
            "the job timeout must be positive"
        );
        job.network.validate()?;
        ensure!(
            matches!(job.container, ContainerSource::DockerContext(_))
                || job.network.build == Network::None {},
            "a job with an image has no build step, so its build network must be none"
        );
        ensure!(
            self.egress.is_some()
                || (job.network.run == Network::None {} && job.network.build == Network::None {}),
            "Buildpool requires an egress signing key for jobs that allow hosts"
        );
        ensure!(
            !job.env
                .keys()
                .any(|name| name.to_ascii_lowercase().ends_with("_proxy")),
            "proxy environment variables are managed by Buildpool"
        );
        ensure!(
            !job.env.contains_key("BUILDPOOL_CACHE_BUST"),
            "BUILDPOOL_CACHE_BUST is reserved"
        );
        job.source = job
            .source
            .canonicalize()
            .context("resolving source directory")?;
        ensure!(job.source.is_dir(), "source must be a directory");
        if let Some(signer) = &self.egress {
            signer.ensure_key_outside(&job.source)?;
            if let ContainerSource::DockerContext(path) = &job.container {
                signer.ensure_key_outside(path)?;
            }
        }
        dagger::validate_paths(job)
    }

    pub(crate) fn request(&self, options: &RunOptions) -> Request {
        Request {
            platform: options
                .platform
                .clone()
                .unwrap_or_else(|| self.config.default_platform.clone()),
            provider: options.provider,
            spot: options.spot_retries.is_some(),
            submitted_ms: now_ms(),
        }
    }

    pub async fn run(&self, mut job: Job, options: RunOptions) -> Result<JobResult> {
        self.prepare(&mut job, &options)?;
        let Slots::Files(dir) = &self.slots else {
            bail!("use the controller to submit a managed job")
        };
        let ticket = Ticket::new(dir, self.request(&options))?;
        self.run_ticket(job, options, &ticket, &CancellationToken::new())
            .await
    }

    pub(crate) async fn run_ticket(
        &self,
        job: Job,
        options: RunOptions,
        ticket: &Ticket,
        cancel: &CancellationToken,
    ) -> Result<JobResult> {
        let internal_paths = match &self.slots {
            Slots::Files(_) => Vec::new(),
            Slots::Sqlite(database) => database.internal_paths(),
        };

        let submitted = Instant::now();
        let limit = u16::from(options.spot_retries.unwrap_or_default()) + 1;
        for number in 1..=limit {
            let started = Instant::now();
            let prior_queue_ms = if number == 1 && ticket.is_managed() {
                now_ms().saturating_sub(ticket.request.submitted_ms)
            } else {
                0
            };
            let mut report = Attempt {
                job: ticket.id.clone(),
                attempt: number,
                submitted_ms: ticket.request.submitted_ms,
                finished_ms: 0,
                platform: ticket.request.platform.clone(),
                worker: None,
                provider: None,
                market: None,
                outcome: Outcome::InfrastructureError,
                timing: Timing {
                    forced_execution: job.fresh,
                    ..Timing::default()
                },
            };
            if let Err(error) = ticket.waiting() {
                report.outcome = if cancel.is_cancelled() {
                    Outcome::Cancelled
                } else {
                    Outcome::InfrastructureError
                };
                report.timing.queue_ms = prior_queue_ms;
                self.record(ticket, report, started, prior_queue_ms);
                return Err(error);
            }
            let wait = options
                .wait_for_slot
                .saturating_sub(Duration::from_millis(prior_queue_ms));
            let connection = if wait.is_zero() && !options.wait_for_slot.is_zero() {
                Err(anyhow::anyhow!("job exceeded its queue deadline"))
            } else {
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => Err(anyhow::anyhow!("job cancelled while waiting for a slot")),
                    outcome = self.acquire(&job, ticket, number, wait, options.timeout) => outcome,
                }
            };
            report.timing.queue_ms = prior_queue_ms.saturating_add(milliseconds(started.elapsed()));
            let Connected {
                session,
                _tunnel,
                slot,
                target,
                connection_ms,
            } = match connection {
                Ok(connection) => connection,
                Err(error) => {
                    report.outcome = if cancel.is_cancelled() {
                        Outcome::Cancelled
                    } else {
                        Outcome::QueueDeadline
                    };
                    self.record(ticket, report, started, prior_queue_ms);
                    return Err(error);
                }
            };
            report.worker = Some(slot.worker.name.clone());
            report.provider = Some(slot.worker.provider);
            report.market = target.as_ref().map(|target| target.market);
            report.timing.connection_ms = Some(connection_ms);
            report.timing.aws_start_to_ready_ms = target
                .as_ref()
                .and_then(|target| target.capacity_requested_ms)
                .filter(|time| *time >= ticket.request.submitted_ms)
                .map(|time| now_ms().saturating_sub(time));

            let execution = match ticket.leased(&slot.worker.name, slot.number) {
                Ok(()) => tokio::select! {
                    biased;
                    _ = cancel.cancelled() => None,
                    outcome = timeout(
                        options.timeout,
                        session.execute(
                            &job,
                            &slot.worker,
                            slot.number,
                            &mut report.timing,
                            &internal_paths,
                            &self.config.source_scoped_caches,
                        ),
                    ) => Some(outcome),
                },
                Err(error) => Some(Ok(Err(error))),
            };
            let _ = timeout(Duration::from_secs(5), session.shutdown()).await;
            drop(_tunnel);
            // A command result remains authoritative even if the worker
            // disappears just after returning it. Only a missing result can retry.
            if cancel.is_cancelled() || execution.is_none() {
                report.outcome = Outcome::Cancelled;
                self.record(ticket, report, started, prior_queue_ms);
                bail!("job cancelled");
            }
            match execution.expect("no execution result is only possible on cancellation") {
                Ok(Ok(mut result)) => {
                    report.outcome = if result.exit_code == 0 {
                        Outcome::Passed
                    } else {
                        Outcome::ExitNonzero
                    };
                    report.timing.total_ms =
                        prior_queue_ms.saturating_add(milliseconds(started.elapsed()));
                    result.wall_ms = if ticket.is_managed() {
                        now_ms().saturating_sub(ticket.request.submitted_ms)
                    } else {
                        milliseconds(submitted.elapsed())
                    };
                    result.attempts = number;
                    result.timing = report.timing.clone();
                    self.record(ticket, report, started, prior_queue_ms);
                    return Ok(result);
                }
                Err(error) => {
                    report.outcome = Outcome::Timeout;
                    self.record(ticket, report, started, prior_queue_ms);
                    return Err(error).context("job exceeded its execution deadline");
                }
                Ok(Err(error)) => {
                    let lost = if let Some(target) = &target
                        && target.market == Market::Spot
                        && !error.is::<dagger::OutputExportFailed>()
                    {
                        tokio::select! {
                            biased;
                            _ = cancel.cancelled() => {
                                report.outcome = Outcome::Cancelled;
                                self.record(ticket, report, started, prior_queue_ms);
                                bail!("job cancelled");
                            }
                            lost = self.confirm_worker_loss(target, &slot.worker.name) => lost,
                        }
                    } else {
                        false
                    };
                    if lost {
                        report.outcome = Outcome::Interrupted;
                    }
                    self.record(ticket, report, started, prior_queue_ms);
                    if lost {
                        // A stale inventory can still list a reclaimed instance.
                        self.slots.mark_draining(&slot.worker.name)?;
                        if number < limit {
                            continue;
                        }
                    }
                    return Err(error);
                }
            }
        }
        unreachable!("every attempt either returns or has another attempt available")
    }

    async fn confirm_worker_loss(&self, target: &Target, worker: &str) -> bool {
        let Some(config) = &self.config.aws else {
            return false;
        };
        let aws = self.aws(config).await;
        // Dagger can disconnect before the new EC2 state is visible.
        timeout(Duration::from_secs(15), async {
            loop {
                match aws.state(&target.id).await {
                    Ok(InstanceState::Gone | InstanceState::Stopped) => return true,
                    Ok(state)
                        if state == InstanceState::Stopping
                            || self.slots.worker_flags(worker).is_ok_and(|flags| flags.0) =>
                    {
                        sleep(Duration::from_secs(1)).await;
                    }
                    _ => return false,
                }
            }
        })
        .await
        .unwrap_or(false)
    }

    fn record(&self, ticket: &Ticket, mut attempt: Attempt, start: Instant, queued_ms: u64) {
        attempt.finished_ms = now_ms();
        attempt.timing.total_ms = queued_ms.saturating_add(milliseconds(start.elapsed()));
        if let Err(error) = ticket.record(&attempt) {
            eprintln!("buildpool: could not record job timing: {error:#}");
        }
    }

    async fn acquire(
        &self,
        job: &Job,
        ticket: &Ticket,
        attempt: u16,
        wait: Duration,
        job_timeout: Duration,
    ) -> Result<Connected> {
        let request = &ticket.request;
        let spot_first = self
            .config
            .aws
            .as_ref()
            .is_some_and(|config| fleet::spot_first(config, request));
        let candidates: Vec<Candidate> = self
            .workers()
            .iter()
            .cloned()
            .map(|worker| Candidate {
                worker,
                target: None,
            })
            .filter(|candidate| matches_request(candidate, request, spot_first))
            .collect();
        let managed = self
            .config
            .aws
            .as_ref()
            .is_some_and(|config| fleet::supports(config, request));
        ensure!(
            !candidates.is_empty() || managed,
            "no configured worker matches {} and the selected provider and market",
            request.platform
        );
        let passes: &[bool] = if spot_first { &[true, false] } else { &[false] };
        let mut cloud = Vec::new();
        let deadline = Instant::now()
            .checked_add(if wait.is_zero() {
                STATIC_CONNECTION_TIMEOUT + NETWORK_ADMISSION_TIMEOUT
            } else {
                wait
            })
            .context("slot wait is too long")?;
        let mut errors = HashMap::new();
        let mut cloud_problem = None;
        let mut refresh = spot_first;
        loop {
            if managed && refresh {
                match timeout(
                    deadline.saturating_duration_since(Instant::now()),
                    self.cloud_candidates(),
                )
                .await
                {
                    Ok(Ok(ready)) => {
                        cloud = ready;
                        cloud_problem = None;
                    }
                    Ok(Err(error)) => cloud_problem = Some(format!("{error:#}")),
                    Err(_) => cloud_problem = Some("AWS inventory refresh timed out".into()),
                }
            }
            for &spot_pass in passes {
                let now = Instant::now();
                let probes = stream::iter(
                    candidates
                        .iter()
                        .chain(&cloud)
                        .filter(|candidate| {
                            matches_request(candidate, request, spot_first)
                                && (!spot_first || spot_pass == is_spot(candidate))
                                && errors
                                    .get(&candidate.worker.name)
                                    .is_none_or(|(until, _)| now >= *until)
                        })
                        .cloned()
                        .collect::<Vec<_>>(),
                )
                .map(|candidate| async move {
                    let Some(slot) = self.slots.try_acquire(&candidate.worker)? else {
                        return Ok(None);
                    };
                    let budget = deadline.saturating_duration_since(Instant::now());
                    let name = candidate.worker.name.clone();
                    let connected = timeout(
                        budget,
                        self.connect(
                            slot,
                            candidate.target,
                            job,
                            &ticket.id,
                            attempt,
                            job_timeout,
                        ),
                    )
                    .await
                    .context("worker readiness timed out")
                    .and_then(|result| result);
                    Ok::<_, anyhow::Error>(Some((name, connected)))
                })
                .buffer_unordered(8);
                tokio::pin!(probes);
                while let Some(result) = probes.next().await {
                    let Some((name, connected)) = result? else {
                        continue;
                    };
                    match connected {
                        Ok(ready) => {
                            // A notice can arrive while the engine connection is opening.
                            if !self.slots.worker_flags(&ready.slot.worker.name)?.0 {
                                return Ok(ready);
                            }
                        }
                        Err(error) => {
                            errors.insert(
                                name,
                                (
                                    Instant::now() + Duration::from_secs(5),
                                    format!("{error:#}"),
                                ),
                            );
                        }
                    }
                }
            }
            let now = Instant::now();
            if now >= deadline || (wait.is_zero() && (refresh || !managed)) {
                break;
            }
            if !wait.is_zero() && (refresh || !managed) {
                sleep_until((now + Duration::from_secs(1)).min(deadline)).await;
            }
            refresh = true;
        }
        let mut detail: Vec<String> = errors
            .into_iter()
            .map(|(name, (_, error))| format!("{name}: {error}"))
            .collect();
        detail.sort();
        detail.extend(cloud_problem);
        if detail.is_empty() {
            if spot_first && request.provider == Some(Provider::Aws) {
                bail!(
                    "no ready Spot or eligible On-Demand fallback slot for {}",
                    request.platform
                );
            }
            bail!("no ready free slot for {}", request.platform);
        }
        bail!(
            "no available worker for {} ({})",
            request.platform,
            detail.join("; ")
        )
    }

    async fn connect(
        &self,
        mut slot: Slot,
        target: Option<Target>,
        job: &Job,
        job_id: &str,
        attempt: u16,
        job_timeout: Duration,
    ) -> Result<Connected> {
        let start = Instant::now();
        let connection_timeout = if target.is_some() {
            MANAGED_CONNECTION_TIMEOUT
        } else {
            STATIC_CONNECTION_TIMEOUT
        };
        let (session, tunnel, verify_proxy) = timeout(connection_timeout, async {
            let mut tunnel = None;
            if let Some(target) = &target {
                let aws = self
                    .config
                    .aws
                    .as_ref()
                    .context("AWS worker without AWS configuration")?;
                if let Some(suffix) = &aws.tailscale_dns_suffix {
                    slot.worker.engine = Some(format!(
                        "tcp://buildpool-{}.{suffix}:{}",
                        target.id, target.port
                    ));
                } else {
                    let port = target.port.try_into()?;
                    let session = Tunnel::open(aws, &target.id, port).await?;
                    slot.worker.engine = Some(session.endpoint.clone());
                    tunnel = Some(session);
                }
            }
            let authorization = self.egress.as_ref().map_or_else(
                || Ok(JobEgress::default()),
                |egress| egress.issue(&job.network, job_id, attempt, job_timeout),
            )?;
            let verify_proxy = authorization.needs_proxy();
            let session = Session::open(
                &self.dagger,
                &slot.worker,
                &job.source,
                job_id,
                attempt,
                authorization,
            )
            .await?;
            Ok::<_, anyhow::Error>((session, tunnel, verify_proxy))
        })
        .await
        .context("engine connection timed out")??;
        timeout(NETWORK_ADMISSION_TIMEOUT, async {
            session.probe_isolation(&slot.worker).await?;
            if verify_proxy {
                let egress = self.egress.as_ref().context("egress signer missing")?;
                session.probe_proxy(&slot.worker, egress).await?;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("worker network admission timed out")??;
        Ok(Connected {
            session,
            _tunnel: tunnel,
            slot,
            target,
            connection_ms: milliseconds(start.elapsed()),
        })
    }
}

fn runtime_config(contents: &str) -> Result<(Config, Option<Egress>)> {
    let (config, egress) = Config::parse_file(contents)?;
    Ok((config, egress.map(Egress::load).transpose()?))
}

fn is_spot(candidate: &Candidate) -> bool {
    candidate
        .target
        .as_ref()
        .is_some_and(|target| target.market == Market::Spot)
}

fn matches_request(candidate: &Candidate, request: &Request, spot_first: bool) -> bool {
    let worker = &candidate.worker;
    if worker.platform != request.platform
        || request
            .provider
            .is_some_and(|provider| provider != worker.provider)
    {
        return false;
    }
    match candidate.target.as_ref() {
        Some(target) if target.market == Market::Spot => request.spot,
        target if worker.provider == Provider::Aws => fleet::allows_on_demand(
            request,
            spot_first,
            target.and_then(|target| target.fallback_after_seconds),
        ),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Networks;

    const CONFIG: &str = r#"default_platform = "linux/amd64"
[[workers]]
name = "engine"
provider = "mac"
platform = "linux/amd64"
slots = 1"#;

    fn job(source: &Path, run: Network, build: Network) -> Job {
        Job {
            source: source.into(),
            container: ContainerSource::Image("alpine".into()),
            argv: vec!["true".into()],
            env: Default::default(),
            exclude: vec![],
            caches: Default::default(),
            output: None,
            fresh: false,
            network: Networks { run, build },
        }
    }

    fn refusal(run: Network, build: Network) -> String {
        let dir = tempfile::tempdir().unwrap();
        let pool = Pool::new(Config::parse(CONFIG).unwrap(), dir.path(), "dagger".into()).unwrap();
        let mut job = job(dir.path(), run, build);
        pool.prepare(&mut job, &RunOptions::default())
            .unwrap_err()
            .to_string()
    }

    fn allow() -> Network {
        Network::Allow {
            hosts: vec!["index.crates.io".into()],
        }
    }

    #[test]
    fn an_allow_job_is_refused_without_egress() {
        assert_eq!(
            refusal(allow(), Network::None {}),
            "Buildpool requires an egress signing key for jobs that allow hosts"
        );
    }

    #[test]
    fn a_build_allow_with_an_image_source_is_refused() {
        let message = refusal(Network::None {}, allow());
        assert!(message.contains("has no build step"), "{message}");
    }

    #[test]
    fn uses_a_signer_only_from_the_runtime_config() {
        let dir = tempfile::tempdir().unwrap();
        let key = crate::egress::tests::fixture(dir.path());
        let config_file = dir.path().join("buildpool.toml");
        let config = format!(
            "{CONFIG}\n[egress]\nsigning_key = {}\n",
            serde_json::json!(key.signing_key)
        );
        std::fs::write(&config_file, &config).unwrap();
        assert_eq!(Config::parse(&config).unwrap().workers.len(), 1);
        let pool = Pool::from_config_file(&config_file, dir.path(), "dagger".into()).unwrap();
        let worktree = dir.path().join("worktree");
        std::fs::create_dir(&worktree).unwrap();
        let mut submitted = job(&worktree, allow(), Network::None {});
        pool.prepare(&mut submitted, &RunOptions::default())
            .unwrap();
        for key in ["HTTPS_PROXY", "https_proxy", "No_Proxy"] {
            submitted.env.insert(key.into(), "invalid".into());
            let error = pool
                .prepare(&mut submitted, &RunOptions::default())
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                "proxy environment variables are managed by Buildpool"
            );
            submitted.env.clear();
        }
        submitted.source = dir.path().to_owned();
        let error = pool
            .prepare(&mut submitted, &RunOptions::default())
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("egress signing key must be outside")
        );
        submitted.source = worktree;
        std::fs::write(dir.path().join("Dockerfile"), "FROM alpine").unwrap();
        submitted.container = ContainerSource::DockerContext(dir.path().to_owned());
        let error = pool
            .prepare(&mut submitted, &RunOptions::default())
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("egress signing key must be outside")
        );
        let db =
            controller::Database::open(&dir.path().join("controller.sqlite"), &config).unwrap();
        let root = dir.path().canonicalize().unwrap();
        let managed = Pool::managed(&config, db, "dagger".into(), &root);
        assert!(
            matches!(managed, Err(error) if error.to_string().contains("egress signing key must be outside"))
        );
    }
}
