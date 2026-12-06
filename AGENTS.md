# Working on Buildpool

Read [README.md](README.md) for CLI usage, configuration, and job metrics. Read [DESIGN.md](DESIGN.md) before changing worker scheduling, isolation, or cache behavior. Use [buildpool.example.toml](buildpool.example.toml) as the configuration reference.

## Code boundaries

- `crates/buildpool` is the reusable Rust library. It owns job execution, worker selection, AWS capacity, persistence, and the controller API and client. `crates/buildpool-cli` translates flags into library calls and displays the result.
- Keep job submission language-agnostic. Foreman and Cargo are consumers of the same command and environment interface.
- In controller mode, SQLite owns the queue, leases, config history, job events, and attempt metrics. Preserve a job's identity across retries and restarts. Keep unobserved metrics null and release worker capacity after cancellation.
- Preserve direct CLI mode and per-worktree writable caches. Follow the cache trust boundary in DESIGN.md when adding shared seeds. Use `--fresh` for checks whose command must execute every time.

## Development and verification

- Run all Rust tooling for Buildpool and Foreman on the dedicated EC2 test worker that `AGENTS.local.md` names. That file is not committed; if it is missing, ask the owner.
- Run `cargo fmt --all --check`, `cargo test --workspace --locked`, and `cargo build --workspace --locked` there. The verified setup uses Rust 1.99.1 and matching Dagger v0.21.12 client and engine. When changing execution or scheduling, exercise the affected path through the CLI and a real Dagger engine on EC2.
- Use temporary checkouts and controller databases for smoke tests. After verification, clean up test processes and temporary files, then stop the dedicated worker with its EBS disk and build cache intact.
- Foreman builds have been verified through Buildpool. Follow the [migration design](DESIGN.md#build-test-and-ci-migration) when moving build, test, and CI jobs. Carry over supported behavior and verify isolation and cancellation in the replacement executor.
