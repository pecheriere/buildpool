# Buildpool

Buildpool sends an argument vector and a source directory to a Dagger engine. A Rust library owns worker selection, slot locks and execution. The `buildpool` binary loads configuration, forwards arguments, and returns the remote command's stdout, stderr, and exit status.

## Configuring workers

Copy `buildpool.example.toml` to `buildpool.toml` and edit the inventory. It shows existing engines and optional AWS-managed capacity.

- The Mac entry uses the local Dagger engine and the selected Docker context unless an engine URI is specified. Use a dedicated Colima profile to set the VM's CPU, RAM, and disk budget.
- Static AWS entries point to ready Dagger engines. Managed AWS entries can wake a configured EC2 instance or request capacity in a configured EC2 Auto Scaling group. Set each platform to match its engine's Linux architecture.
- All invocations on the submission machine must use the same `--state-dir` and stable worker names to share slot limits. The default state directory is `.buildpool-state` beside the configuration file.

```sh
buildpool --config buildpool.toml workers
buildpool --config buildpool.toml run --platform linux/amd64 --image alpine:3.22 -- uname -m
```

Run with `--provider mac` or `--provider aws` to constrain placement. Without a provider filter, the first reachable compatible worker with a free slot wins. Configure the same platform on eligible workers when you want either machine to produce the same target binary.

## AWS lifecycle

`[aws]` uses the official Rust SDK for EC2, Auto Scaling, and optional SQS events. Set `profile` to an existing AWS profile, including one bootstrapped with `aws login --profile NAME`, or use an IAM role when running on AWS. The default SSM transport needs AWS CLI v2 and the Session Manager plugin. Each worker needs a private Dagger endpoint and a working SSM agent for that transport.

For direct Tailscale transport, set `tailscale_dns_suffix` to your MagicDNS domain and enroll each EC2 worker as `buildpool-<instance-id>`. Serve the Dagger port on the tailnet interface and restrict it to the submitter. The direct path uses the SDK for capacity and connects to Dagger without spawning the AWS CLI. Worker enrollment and tailnet access rules belong to the worker bootstrap.

```sh
buildpool --config buildpool.toml manage
buildpool --config buildpool.toml run --provider aws --platform linux/amd64 \
  --spot-retries 1 --timings --image alpine:3.22 -- uname -m
buildpool --config buildpool.toml stats
```

`run` can request capacity while a job waits. Keep `manage` running on the submitting machine to reconcile when no jobs are being submitted. Use the same state directory for both. `manage --once` performs one tick. Set `idle_seconds` to release idle capacity. A standalone instance stops with its EBS disk intact. A fleet worker is drained and retired down to the ASG minimum. Omit the setting to keep capacity warm.

An AWS fleet refers to an existing, dedicated ASG with instance-count capacity. Use instance types that can all provide the configured platform and slot count, preinstall the engine, and keep Buildpool as the only capacity controller for the group. Configure Spot groups in AWS with a Spot-only purchase policy, `price-capacity-optimized` allocation, and Capacity Rebalancing. Buildpool honors its own `max_instances` and the group's maximum. Optional `interruption_queue` is a dedicated SQS queue receiving EC2 rebalance recommendations and Spot interruption warnings from EventBridge.

`--spot-retries N` opts a restartable command into Spot. `N` bounds retries after confirmed worker loss. Command exits and local timeouts are final. To allow requests for On-Demand fallback for Spot jobs, configure `fallback_after_seconds` on an On-Demand fleet. Cached build state on retired fleet workers is disposable. Automatic trusted seed publication is future work.

`--timings` prints the final attempt's timings to stderr. `stats` reads local p50/p95 measurements and interruption counts. Add `--attempts` for individual JSON records. Connection and AWS startup overlap queue wait. Dagger's execution request includes image preparation and cache lookup. Uploaded bytes and exact Dagger cache hits require engine telemetry and are currently unavailable in the CLI's summary. Dagger sessions carry the job and attempt labels for trace correlation.

## Builds

Source files are filtered using Git ignore rules and mounted under `/workspace`. Pass `--env NAME=VALUE` for declared environment variables and `--exclude GLOB` for other files to omit. Ordinary commands can replay cached results. Use `--fresh` for live tests or commands that must execute each time.

Use `--image IMAGE` for an OCI image or `--docker-context DIR` for a directory containing a `Dockerfile`. Dagger builds the latter on the selected worker. Dockerfile builds report context transfer and image preparation together as `environment_ms`, separately from source sync and the command request.

```sh
buildpool run --source . --platform linux/amd64 --image rust:1.99.1-bookworm \
  --cache cargo-home=/usr/local/cargo/registry --cache target=/workspace/target \
  -- cargo build --locked
```

A named writable cache is keyed by the canonical source path and Linux platform. It persists across edits in one worktree. Distinct worktrees receive distinct cache volumes, which also means they have different action inputs when you enable those volumes. Use a regular file outside the mutable cache when exporting a build result. For example, a build wrapper can copy a binary to `/workspace/build-result`, then pass `--output build-result --out /path/to/new/file`.

A job exit code is forwarded. Buildpool uses exit code 125 for its own failures and 130 for interruption. The job timeout includes source import and file export. Outputs are returned when the command finishes. A shared coordinator across submitting machines and a native executor for the full Foreman sandbox suite are follow-on work.

## Development

Build and test this workspace on the dedicated AWS test instance. Use the pinned Dagger v0.21.12 client and engine for the initial adapter. Run `cargo test --workspace --locked` and `cargo build --workspace --locked` there. The job command accepts any language or tool supported by the selected image.

See [the design](DESIGN.md) for provider and scheduling boundaries.
