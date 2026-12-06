//! Schedule arbitrary commands on a configured pool of Dagger engines.
//!
//! Processes on the same submission host share a pool by using the same state
//! directory. Workers advertise a Linux platform and a fixed number of slots.
mod aws;
mod config;
mod dagger;
mod fleet;
mod history;
mod queue;
mod slots;

pub use config::{AwsConfig, AwsFleet, AwsInstance, Config, Market, Provider, Worker};
pub use history::{Attempt, Outcome, Percentiles, Stats, Timing};

use anyhow::{Context, Result, bail, ensure};
use aws::{Aws, InstanceState, Tunnel};
use dagger::Session;
use fleet::{Candidate, Target};
use futures::{StreamExt, stream};
use queue::{Request, Ticket, milliseconds, now_ms};
use slots::{Slot, Slots};
use std::{
    collections::{BTreeMap, HashMap},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    sync::OnceCell,
    time::{Instant, sleep_until, timeout},
};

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

pub enum ContainerSource {
    Image(String),
    DockerContext(PathBuf),
}

pub struct Output {
    pub path: PathBuf,
    pub destination: PathBuf,
}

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

pub struct Pool {
    config: Config,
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
            slots: Slots::open(state)?,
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
        history::attempts(
            self.slots.directory(),
            now_ms().saturating_sub(milliseconds(since)),
        )
    }

    pub fn stats(&self, since: Duration) -> Result<Stats> {
        Ok(Stats::from_attempts(&self.history(since)?))
    }

    pub async fn run(&self, mut job: Job, options: RunOptions) -> Result<JobResult> {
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
        ensure!(
            !job.env.contains_key("BUILDPOOL_CACHE_BUST"),
            "BUILDPOOL_CACHE_BUST is reserved"
        );
        job.source = job
            .source
            .canonicalize()
            .context("resolving source directory")?;
        ensure!(job.source.is_dir(), "source must be a directory");
        dagger::validate_paths(&job)?;

        let submitted = Instant::now();
        let ticket = Ticket::new(
            self.slots.directory(),
            Request {
                platform: options
                    .platform
                    .clone()
                    .unwrap_or_else(|| self.config.default_platform.clone()),
                provider: options.provider,
                spot: options.spot_retries.is_some(),
                submitted_ms: now_ms(),
            },
        )?;
        let limit = u16::from(options.spot_retries.unwrap_or_default()) + 1;
        for number in 1..=limit {
            let started = Instant::now();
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
            ticket.waiting()?;
            let connection = self
                .acquire(&job.source, &ticket, number, options.wait_for_slot)
                .await;
            report.timing.queue_ms = milliseconds(started.elapsed());
            let Connected {
                session,
                _tunnel,
                slot,
                target,
                connection_ms,
            } = match connection {
                Ok(connection) => connection,
                Err(error) => {
                    report.outcome = Outcome::QueueDeadline;
                    self.record(report, started);
                    return Err(error);
                }
            };
            ticket.leased()?;
            report.worker = Some(slot.worker.name.clone());
            report.provider = Some(slot.worker.provider);
            report.market = target.as_ref().map(|target| target.market);
            report.timing.connection_ms = Some(connection_ms);
            report.timing.aws_start_to_ready_ms = target
                .as_ref()
                .and_then(|target| target.capacity_requested_ms)
                .filter(|time| *time >= ticket.request.submitted_ms)
                .map(|time| now_ms().saturating_sub(time));

            let execution = timeout(
                options.timeout,
                session.execute(&job, &slot.worker, slot.number, &mut report.timing),
            )
            .await;
            let _ = timeout(Duration::from_secs(5), session.shutdown()).await;
            drop(_tunnel);
            drop(slot);
            // A command result remains authoritative even if the worker
            // disappears just after returning it. Only a missing result can retry.
            match execution {
                Ok(Ok(mut result)) => {
                    report.outcome = if result.exit_code == 0 {
                        Outcome::Passed
                    } else {
                        Outcome::ExitNonzero
                    };
                    report.timing.total_ms = milliseconds(started.elapsed());
                    result.wall_ms = milliseconds(submitted.elapsed());
                    result.attempts = number;
                    result.timing = report.timing.clone();
                    self.record(report, started);
                    return Ok(result);
                }
                Err(error) => {
                    report.outcome = Outcome::Timeout;
                    self.record(report, started);
                    return Err(error).context("job exceeded its execution deadline");
                }
                Ok(Err(error)) => {
                    let mut retry = false;
                    if let Some(target) = &target
                        && target.market == Market::Spot
                        && let Some(config) = &self.config.aws
                        && matches!(
                            self.aws(config).await.state(&target.id).await,
                            Ok(InstanceState::Gone | InstanceState::Stopped)
                        )
                    {
                        report.outcome = Outcome::Interrupted;
                        retry = number < limit;
                    }
                    self.record(report, started);
                    if !retry {
                        return Err(error);
                    }
                }
            }
        }
        unreachable!("every attempt either returns or has another attempt available")
    }

    fn record(&self, mut attempt: Attempt, start: Instant) {
        attempt.finished_ms = now_ms();
        attempt.timing.total_ms = milliseconds(start.elapsed());
        if let Err(error) = history::append(self.slots.directory(), &attempt) {
            eprintln!("buildpool: could not record job timing: {error:#}");
        }
    }

    async fn acquire(
        &self,
        source: &Path,
        ticket: &Ticket,
        attempt: u16,
        wait: Duration,
    ) -> Result<Connected> {
        let request = &ticket.request;
        let mut candidates: Vec<Candidate> = self
            .workers()
            .iter()
            .filter(|worker| matches_request(worker, None, request))
            .cloned()
            .map(|worker| Candidate {
                worker,
                target: None,
            })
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
        let static_count = candidates.len();
        let deadline = Instant::now()
            .checked_add(if wait.is_zero() {
                Duration::from_secs(12)
            } else {
                wait
            })
            .context("slot wait is too long")?;
        let mut errors = HashMap::new();
        let mut cloud_problem = None;
        let mut refreshed = false;
        loop {
            let now = Instant::now();
            let probes =
                stream::iter(
                    candidates
                        .iter()
                        .filter(|candidate| {
                            errors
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
                    let budget = deadline.saturating_duration_since(Instant::now()).min(
                        Duration::from_secs(if candidate.target.is_some() { 25 } else { 12 }),
                    );
                    let name = candidate.worker.name.clone();
                    let connected = timeout(
                        budget,
                        self.connect(slot, candidate.target, source, &ticket.id, attempt),
                    )
                    .await
                    .context("engine connection timed out")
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
                    Ok(ready) => return Ok(ready),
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
            let now = Instant::now();
            if now >= deadline || (wait.is_zero() && (refreshed || !managed)) {
                break;
            }
            if managed {
                refreshed = true;
                match timeout(
                    deadline.saturating_duration_since(now),
                    self.cloud_candidates(),
                )
                .await
                {
                    Ok(Ok(ready)) => {
                        candidates.truncate(static_count);
                        candidates.extend(ready.into_iter().filter(|candidate| {
                            matches_request(&candidate.worker, candidate.target.as_ref(), request)
                        }));
                        cloud_problem = None;
                    }
                    Ok(Err(error)) => cloud_problem = Some(format!("{error:#}")),
                    Err(_) => cloud_problem = Some("AWS inventory refresh timed out".into()),
                }
            }
            if wait.is_zero() {
                continue;
            }
            if static_count == candidates.len() || refreshed {
                sleep_until((Instant::now() + Duration::from_secs(1)).min(deadline)).await;
            }
        }
        let mut detail: Vec<String> = errors
            .into_iter()
            .map(|(name, (_, error))| format!("{name}: {error}"))
            .collect();
        detail.sort();
        detail.extend(cloud_problem);
        if detail.is_empty() {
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
        source: &Path,
        job_id: &str,
        attempt: u16,
    ) -> Result<Connected> {
        let start = Instant::now();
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
        let session = Session::open(&self.dagger, &slot.worker, source, job_id, attempt).await?;
        Ok(Connected {
            session,
            _tunnel: tunnel,
            slot,
            target,
            connection_ms: milliseconds(start.elapsed()),
        })
    }
}

fn matches_request(worker: &Worker, target: Option<&Target>, request: &Request) -> bool {
    worker.platform == request.platform
        && request
            .provider
            .is_none_or(|provider| provider == worker.provider)
        && target.is_none_or(|target| target.market == Market::OnDemand || request.spot)
}
