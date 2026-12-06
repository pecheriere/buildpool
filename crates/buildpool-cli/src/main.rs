use anyhow::{Context, Result, ensure};
use buildpool::{Config, ContainerSource, Job, Output, Pool, Provider, RunOptions};
use clap::{Parser, Subcommand, ValueEnum};
use std::{
    collections::BTreeMap,
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};

#[derive(Parser)]
#[command(about = "Run commands on the first available compatible worker")]
struct Cli {
    #[arg(
        long,
        global = true,
        env = "BUILDPOOL_CONFIG",
        default_value = "buildpool.toml"
    )]
    config: PathBuf,
    #[arg(long, global = true, env = "BUILDPOOL_STATE_DIR")]
    state_dir: Option<PathBuf>,
    #[arg(
        long,
        global = true,
        env = "BUILDPOOL_DAGGER",
        default_value = "dagger"
    )]
    dagger: PathBuf,
    #[command(subcommand)]
    command: Action,
}

#[derive(Subcommand)]
enum Action {
    /// List configured worker capacity.
    Workers,
    /// Maintain configured AWS capacity and release idle workers.
    Manage {
        #[arg(long)]
        once: bool,
        #[arg(long, default_value_t = 5)]
        interval_seconds: u64,
    },
    /// Read timing and interruption history from the submitting machine.
    Stats {
        #[arg(long, default_value_t = 86400)]
        since_seconds: u64,
        /// Emit the individual attempt records as JSON.
        #[arg(long)]
        attempts: bool,
    },
    /// Run a command in a container with the source tree mounted at /workspace.
    Run {
        #[arg(long, default_value = ".")]
        source: PathBuf,
        #[arg(
            long,
            required_unless_present = "docker_context",
            conflicts_with = "docker_context"
        )]
        image: Option<String>,
        /// Build the base environment from a Dockerfile on the worker.
        #[arg(long)]
        docker_context: Option<PathBuf>,
        #[arg(long)]
        platform: Option<String>,
        #[arg(long, value_enum)]
        provider: Option<ProviderArg>,
        #[arg(long, value_name = "NAME=VALUE")]
        env: Vec<String>,
        #[arg(long)]
        exclude: Vec<String>,
        /// Mount a writable cache scoped to this worktree and platform.
        #[arg(long, value_name = "NAME=/CONTAINER/PATH")]
        cache: Vec<String>,
        /// Export a regular file relative to the source directory on success.
        #[arg(long, requires = "out")]
        output: Option<PathBuf>,
        /// New local path for the exported file.
        #[arg(long, requires = "output")]
        out: Option<PathBuf>,
        /// Bypass the cached result for this command.
        #[arg(long)]
        fresh: bool,
        /// Allow a restartable command on Spot and limit its interruption retries.
        #[arg(long)]
        spot_retries: Option<u8>,
        /// Print a timing summary to stderr after the result.
        #[arg(long)]
        timings: bool,
        #[arg(long, default_value_t = 180)]
        wait_seconds: u64,
        #[arg(long, default_value_t = 1800)]
        timeout_seconds: u64,
        #[arg(last = true, required = true, num_args = 1..)]
        argv: Vec<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum ProviderArg {
    Mac,
    Aws,
}

impl From<ProviderArg> for Provider {
    fn from(value: ProviderArg) -> Self {
        match value {
            ProviderArg::Mac => Self::Mac,
            ProviderArg::Aws => Self::Aws,
        }
    }
}

fn environment(values: Vec<String>) -> Result<BTreeMap<String, String>> {
    let mut env = BTreeMap::new();
    for pair in values {
        let (name, value) = pair.split_once('=').context("--env needs NAME=VALUE")?;
        let mut chars = name.bytes();
        ensure!(
            chars
                .next()
                .is_some_and(|byte| byte.is_ascii_alphabetic() || byte == b'_')
                && chars.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_'),
            "invalid environment variable name: {name:?}"
        );
        ensure!(
            env.insert(name.into(), value.into()).is_none(),
            "duplicate environment variable {name}"
        );
    }
    Ok(env)
}

fn cache_mounts(values: Vec<String>) -> Result<BTreeMap<String, PathBuf>> {
    let mut mounts = BTreeMap::new();
    for pair in values {
        let (name, path) = pair
            .split_once('=')
            .context("--cache needs NAME=/CONTAINER/PATH")?;
        ensure!(!name.is_empty(), "cache name is empty");
        ensure!(
            mounts.insert(name.into(), path.into()).is_none(),
            "duplicate cache {name}"
        );
    }
    Ok(mounts)
}

async fn run(cli: Cli) -> Result<u8> {
    let config = Config::load(&cli.config)?;
    let state = cli
        .state_dir
        .unwrap_or_else(|| cli.config.with_file_name(".buildpool-state"));
    let pool = Pool::new(config, &state, cli.dagger)?;
    match cli.command {
        Action::Workers => {
            for worker in pool.workers() {
                println!(
                    "{}\t{}\t{}\t{}",
                    worker.name, worker.provider, worker.platform, worker.slots
                );
            }
            Ok(0)
        }
        Action::Manage {
            once,
            interval_seconds,
        } => {
            ensure!(
                interval_seconds > 0,
                "the reconciliation interval must be positive"
            );
            if once {
                println!(
                    "{} managed workers ready to probe",
                    pool.reconcile().await?.len()
                );
                return Ok(0);
            }
            let mut interval = tokio::time::interval(Duration::from_secs(interval_seconds));
            interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let interrupt = tokio::signal::ctrl_c();
            tokio::pin!(interrupt);
            loop {
                tokio::select! {
                    signal = &mut interrupt => { signal?; return Ok(0); }
                    _ = interval.tick() => {
                        if let Err(error) = pool.reconcile().await {
                            eprintln!("buildpool: AWS reconciliation failed: {error:#}");
                        }
                    }
                }
            }
        }
        Action::Stats {
            since_seconds,
            attempts,
        } => {
            let since = Duration::from_secs(since_seconds);
            if attempts {
                serde_json::to_writer_pretty(io::stdout().lock(), &pool.history(since)?)?;
            } else {
                serde_json::to_writer_pretty(io::stdout().lock(), &pool.stats(since)?)?;
            }
            println!();
            Ok(0)
        }
        Action::Run {
            source,
            image,
            docker_context,
            platform,
            provider,
            env,
            exclude,
            cache,
            output,
            out,
            fresh,
            spot_retries,
            timings,
            wait_seconds,
            timeout_seconds,
            argv,
        } => {
            let output = output
                .zip(out)
                .map(|(path, destination)| Output { path, destination });
            let job = Job {
                source,
                container: match (image, docker_context) {
                    (Some(image), None) => ContainerSource::Image(image),
                    (None, Some(path)) => ContainerSource::DockerContext(path),
                    _ => unreachable!("clap enforces exactly one container source"),
                },
                argv,
                env: environment(env)?,
                exclude,
                caches: cache_mounts(cache)?,
                output,
                fresh,
            };
            let options = RunOptions {
                platform,
                provider: provider.map(Into::into),
                wait_for_slot: Duration::from_secs(wait_seconds),
                timeout: Duration::from_secs(timeout_seconds),
                spot_retries,
            };
            let result = tokio::select! {
                result = pool.run(job, options) => result?,
                signal = tokio::signal::ctrl_c() => {
                    signal.context("waiting for interrupt")?;
                    return Ok(130);
                }
            };
            io::stdout().lock().write_all(result.stdout.as_bytes())?;
            io::stderr().lock().write_all(result.stderr.as_bytes())?;
            if timings {
                eprintln!(
                    "buildpool: {} in {} ms across {} attempt(s); final attempt {}",
                    result.worker,
                    result.wall_ms,
                    result.attempts,
                    serde_json::to_string(&result.timing)?
                );
            }
            Ok(result.exit_code)
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Cli::parse()).await {
        Ok(code) => ExitCode::from(code),
        Err(error) => {
            eprintln!("buildpool: {error:#}");
            ExitCode::from(125)
        }
    }
}
