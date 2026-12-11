use anyhow::{Context, Result, bail};
use buildpool::upgrade::{Candidate, Client, Mode};
use clap::{Args, Subcommand, ValueEnum};
use std::io::{self, BufRead, IsTerminal, Write};

#[derive(Args)]
pub(crate) struct Options {
    /// HTTPS origin of the private upgrade coordinator.
    #[arg(long, env = "BUILDPOOL_UPGRADE_URL", global = true)]
    url: Option<String>,
    /// Upgrade environment to inspect or change.
    #[arg(long, env = "BUILDPOOL_UPGRADE_ENVIRONMENT", global = true)]
    environment: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Approve this exact candidate without an interactive prompt.
    Apply(Decision),
    /// Dismiss this exact candidate.
    Decline(Decision),
    /// Show the current rollout or a rollout by its ID.
    Status { rollout_id: Option<String> },
    /// Show the current policy or set the policy for future upgrades.
    Policy {
        #[arg(value_enum)]
        mode: Option<ModeArg>,
        /// Require this environment generation when changing policy.
        #[arg(long, requires = "mode")]
        expected_generation: Option<u64>,
    },
}

#[derive(Args)]
struct Decision {
    candidate_id: String,
    /// Require this environment generation when deciding.
    #[arg(long)]
    expected_generation: Option<u64>,
}

#[derive(Clone, Copy, ValueEnum)]
enum ModeArg {
    Confirm,
    Auto,
}

impl From<ModeArg> for Mode {
    fn from(mode: ModeArg) -> Self {
        match mode {
            ModeArg::Confirm => Self::Confirm,
            ModeArg::Auto => Self::Auto,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Choice {
    Apply,
    Decline,
    Closed,
}

pub(crate) async fn run(options: Options) -> Result<()> {
    let client = Client::new(
        options
            .url
            .as_deref()
            .context("pass --url or set BUILDPOOL_UPGRADE_URL")?,
        options
            .environment
            .context("pass --environment or set BUILDPOOL_UPGRADE_ENVIRONMENT")?,
        &std::env::var("BUILDPOOL_UPGRADE_TOKEN")
            .context("set BUILDPOOL_UPGRADE_TOKEN for the private upgrade coordinator")?,
    )?;
    match options.command {
        None => offer(&client).await,
        Some(Command::Apply(decision)) => super::print_json(
            &client
                .apply(
                    &decision.candidate_id,
                    generation(&client, decision.expected_generation).await?,
                )
                .await?,
        ),
        Some(Command::Decline(decision)) => super::print_json(
            &client
                .decline(
                    &decision.candidate_id,
                    generation(&client, decision.expected_generation).await?,
                )
                .await?,
        ),
        Some(Command::Status { rollout_id }) => {
            super::print_json(&client.status(rollout_id.as_deref()).await?)
        }
        Some(Command::Policy {
            mode: Some(mode),
            expected_generation,
        }) => super::print_json(
            &client
                .policy(mode.into(), generation(&client, expected_generation).await?)
                .await?,
        ),
        Some(Command::Policy { mode: None, .. }) => {
            let candidates = client.candidates().await?;
            super::print_json(&serde_json::json!({
                "environment": candidates.environment,
                "generation": candidates.generation,
                "mode": candidates.mode,
            }))
        }
    }
}

async fn generation(client: &Client, expected: Option<u64>) -> Result<u64> {
    match expected {
        Some(expected) => Ok(expected),
        None => Ok(client.candidates().await?.generation),
    }
}

async fn offer(client: &Client) -> Result<()> {
    let candidates = client.candidates().await?;
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return super::print_json(&candidates);
    }
    let Some(candidate) = candidates
        .candidates
        .iter()
        .find(|candidate| candidate.state == "eligible")
    else {
        return super::print_json(&candidates);
    };
    let choice = tokio::task::block_in_place(|| {
        prompt(
            &mut io::stdin().lock(),
            &mut io::stdout().lock(),
            &candidates.environment,
            candidate,
        )
    })?;
    match choice {
        Choice::Apply => super::print_json(
            &client
                .apply(&candidate.candidate_id, candidates.generation)
                .await?,
        ),
        Choice::Decline => super::print_json(
            &client
                .decline(&candidate.candidate_id, candidates.generation)
                .await?,
        ),
        Choice::Closed => Ok(()),
    }
}

fn prompt(
    stdin: &mut impl BufRead,
    stdout: &mut impl Write,
    environment: &str,
    candidate: &Candidate,
) -> Result<Choice> {
    writeln!(
        stdout,
        "Buildpool {:?} is ready for {:?} (candidate {:?}).",
        candidate.version, environment, candidate.candidate_id,
    )?;
    write!(
        stdout,
        "Apply this release? [y/N] (no dismisses this offer) "
    )?;
    stdout.flush()?;
    let mut answer = String::new();
    if stdin.read_line(&mut answer)? == 0 {
        return Ok(Choice::Closed);
    }
    match answer.trim().to_ascii_lowercase().as_str() {
        "yes" | "y" => Ok(Choice::Apply),
        "no" | "n" | "" => Ok(Choice::Decline),
        _ => bail!("enter yes or no to decide on an upgrade"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upgrade_prompt_distinguishes_approval_decline_and_closed_input() {
        let candidate = Candidate {
            candidate_id: "candidate-v071".into(),
            version: "v0.7.1".into(),
            state: "eligible".into(),
            reason: None,
        };
        for (input, expected) in [
            ("yes\n", Some(Choice::Apply)),
            ("No\n", Some(Choice::Decline)),
            ("\n", Some(Choice::Decline)),
            ("", Some(Choice::Closed)),
            ("maybe\n", None),
        ] {
            let mut output = Vec::new();
            let choice = prompt(&mut input.as_bytes(), &mut output, "test", &candidate);
            assert_eq!(choice.ok(), expected);
            let output = String::from_utf8(output).unwrap();
            assert!(output.contains("candidate-v071"));
        }
    }
}
