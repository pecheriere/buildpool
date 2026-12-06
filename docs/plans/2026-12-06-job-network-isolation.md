# Job network isolation (foreman items fm-oj7pc.11 and fm-oj7pc.2)

In plain words:

1. Today a Buildpool job can reach anything the worker can reach. Its container sits on the Dagger engine's bridge, and the engine listens for API calls on every address inside its own network namespace, so a job can probably reach the engine's API at the bridge gateway. Whoever reaches that API controls a privileged engine, which means root on the worker and the worker's AWS role. A job can also reach the EC2 metadata address, the internet, and anything the worker can route to.
2. The first pull request (N0) closes the engine API and the metadata address. It is a worker bootstrap script in this repository, and it changes nothing in the Rust code. foreman's phase 1 waits on it. Jobs keep their internet access after N0, because foreman's phase 1 checks need crates.io.
3. Then, step by step, every job gets no network by default and reaches only the hosts it lists, through an allowlisting proxy on the worker. The controller signs a short-lived token for each job's host list, and the proxy checks it. A worker that does not prove it enforces this before each job does not get the job.
4. foreman's checks need two hosts, `index.crates.io` and `static.crates.io`, to download crates into each worktree's fresh cargo cache. So "no network for every job" alone would break them. The deny-all parts still land first (N1, N2); the allowlist parts follow (E1 to E6). The controller that requires a network policy is deployed only together with the allowlist and a foreman that sends a host list; until then, foreman's checks keep running as phase 1 runs them.
5. It is 9 pull requests. N0 is reviewed W-tier style (one Opus review of its exact head) and verified on the EC2 test worker. Two calls are the owner's: the AWS operator access used for EC2 checks, and how the proxy binary reaches the workers (recommended: a release asset from a signed tag).

Tags: **[call]** = this planner's choice, **[guess]** = an assumption not checked. Untagged = checked in the code at `741c901` (U1's head, [#2](https://github.com/pecheriere/buildpool/pull/2)), or a ruling of the foreman controller (2026-12-06). File and line references are at `741c901`; `job.rs`, `dagger.rs`, `engine.rs`, `server.rs`, `database.rs` and `config.rs` are the same at `public-baseline` (`bc2c0da`).

## What is there today

- No Buildpool code runs on a worker. The controller reaches the engine over an SSM port forward (`aws.rs:253-316`) or Tailscale MagicDNS (`engine.rs:466-470`), and runs one local `dagger session` per job (`dagger.rs:57-120`).
- The job is one GraphQL query: the source directory, an image or a `dockerBuild` of a context (`dagger.rs:162-187`), env variables, per-worktree cache volumes (`dagger.rs:200-217`, key = source path, platform and cache name), then `withExec(args, expect: ANY)` (`dagger.rs:227-230`). `withExec` has no network option in v0.21.12 (`ContainerWithExecOpts` has none), and `dockerBuild` takes `buildArgs` and `secrets` (`DirectoryDockerBuildOpts`).
- The worker bootstrap used so far lives outside this repository. It runs the engine as `docker run --privileged -p 127.0.0.1:1234:1234 registry.dagger.io/engine:v0.21.12 --addr tcp://0.0.0.0:1234`. The launch sets `HttpTokens=required` and `HttpPutResponseHopLimit=1`.
- The engine's job network is a CNI bridge, `dagger0`, `10.87.0.0/16`, gateway and dnsmasq at `10.87.0.1`, with masquerading **[guess, from the engine's defaults]**. Every `withExec` and every `RUN` step of a `dockerBuild` runs on it.
- The API refuses bad submissions with JSON `{"error": …}` (`server.rs:157-177`), except a body that does not deserialize: axum's `Json` extractor answers that itself, and the client then shows only `controller request failed` (`client.rs:65-75`).
- A stored job that no longer deserializes stops the scheduler: `claim()` parses the stored spec with `?` (`database.rs:347`) and `schedule` returns the error (`server.rs:406`).

## Does foreman's phase 1 need network inside a job?

Yes, two hosts, and nothing else.

- Each check is `cargo … --locked` (foreman's `foreman.toml` `checks`), not `--offline`. Its `CARGO_HOME` is a Buildpool cache volume (`/bench-cache/cargo-home` in the pilot launcher), and the cache key includes the source path (`dagger.rs:201-203`). Every foreman run uses a new worktree path, so the first check of every run starts with an empty cargo home and downloads every crate the lockfile names. foreman's own `cargo fetch` fills foreman's cargo home on the Mac, which the job never sees.
- foreman already runs these checks on the Mac under srt with network only to its `[permissions] network` default: `index.crates.io`, `static.crates.io`, `crates.io`, `static.rust-lang.org`. So the test suite needs no other host. Cargo's sparse index names `static.crates.io` as its download host (`https://index.crates.io/config.json`, checked 2026-12-06).
- The image build (foreman's Docker context, phase 1 PR F) needs many hosts at `dockerBuild` time: the Ubuntu archive, `apt.postgresql.org`, `static.rust-lang.org`, GitHub release downloads, `nodejs.org`, PyPI and npm **[guess, from F's planned Dockerfile]**. The build is cached and reruns only when the context changes.
- Phase 2 agent commands need the same crates.io hosts, and the runner's crate additions need the index.

So deny-all for every job breaks every foreman check on a cold cache: cargo fails, the job ends with an exit code, and phase 1 counts that as a failed check, not as a fallback. That is why the network policy is a required field (N1) and why it deploys only with the allowlist.

## Each part against the simpler default (deny-all for every job)

| Part | What breaks or is lost without it | Verdict |
|---|---|---|
| Firewall on the worker (nftables, outside the job) | Nothing is enforced at all. It *is* the deny-all. | Keep. N0 takes the urgent half (engine API, host services, metadata, tailnet), N2 the rest. |
| Allowlisting proxy (`buildpool-egress`) | No job reaches any host. foreman's checks on a cold cargo cache fail (above), its Docker context cannot build, and phase 2 cannot move agent commands. The alternatives are worse: an IP allowlist in nftables opens whole CDNs (crates.io and GitHub sit behind shared CDN addresses, which rotate), and a shared writable crate cache breaks the cache trust boundary (`DESIGN.md:58`). A trusted read-only crate seed would cover most runs but not a lockfile change; it can come later. | Keep, after deny-all. |
| Signed per-job tokens | The proxy cannot tell jobs apart: they all come from `dagger0`, and Buildpool never learns their addresses. Without a credential every job, including a `None` job, gets the proxy's whole list, so `None` would be false. A per-job secret pushed to the worker needs a worker agent (rejected: no Buildpool code runs there). An Ed25519 signature needs only the public key on the worker, so the worker holds no secret. | Keep. HMAC would put a signing secret on every worker. |
| Per-session probe | The controller cannot know that a worker enforces anything: the firewall lives in the bootstrap, outside Buildpool's code. A worker started from an older bootstrap, a flushed ruleset, a hand-started engine or a Mac engine would run a `None` job with open network, silently. Checking once at readiness would miss changes during the worker's life. Cost: one cached-image exec per job **[guess: under 1 s]**, measured in the attempt timings. | Keep, per session. |
| Required `Job.network` | A default must exist. Default `None`: a client that predates it (foreman phase 1) gets deny-all, its checks fail with exit codes and count as real failures. Default open: isolation is opt-in, which defeats it. Required: an old client gets a 400 with the reason and foreman falls back to the Mac, logged. | Keep. N1. |
| Build-step network | Without it, `RUN` steps of a `dockerBuild` have no network, and foreman's Docker context (phase 1 PR F) cannot install anything. The alternatives: an operator-wide build list (any job's Dockerfile could reach it, even a `None` job), the job's own list (the design report's pick; every check would then reach GitHub and PyPI too, an easy exfiltration path), or prebuilt images pulled by digest (the engine pulls in the host namespace, outside the firewall; needs a registry and changes phase 1's Docker-context-only decision). | Keep, with its own list on the Docker context, not the job's run list **[call]**. Fallback if the build cache test fails: prebuilt images (question Q4). |

## Decisions this plan makes

- **Mechanism A.** The engine runs in the worker's host network namespace (`--network host`) and listens only on `127.0.0.1:1234`. An nftables table `inet buildpool`, loaded at boot before Docker, filters `dagger0`. Allowed traffic goes through `buildpool-egress`, a CONNECT-only proxy on the gateway address. The rejected mechanisms, from the design review: a per-job agent that pushes rules (one slot per engine), a Dagger fork with a per-exec "no network" mode, and `unshare` inside the exec (enforcement inside the container).
- **N0 is the engine in the host namespace [call].** Binding `127.0.0.1` inside the engine's own namespace does not work with Docker's `-p` (it forwards to the container address, not its loopback). In the host namespace the listener on `127.0.0.1` refuses connections to `10.87.0.1`, and the input rule drops anything else from `dagger0`, including packets addressed to `127.0.0.1` if `route_localnet` is ever on. This is the layout mechanism A needs anyway, so nothing in N0 is redone later. Fallback, if the engine misbehaves in the host namespace on EC2: keep its own namespace, listen on a unix socket only (`--addr unix:///run/dagger/engine.sock`, bind-mounted), and expose it on `127.0.0.1:1234` with `systemd-socket-proxyd`. Either way the SSM forward (`aws.rs:273-276`, `portNumber`) and `tailscale serve` keep working unchanged.
- **One self-contained bootstrap [call].** `ops/worker/bootstrap.sh` is EC2 user data and also reapplies over SSM: it writes the nftables file, the systemd units and the Docker drop-in from heredocs, so nothing else has to reach the worker. It is idempotent: it replaces the engine container and keeps the `dagger-engine-cache` volume. It holds no account, instance, subnet or profile ids.
- **Fail closed at boot.** `buildpool-firewall.service` (oneshot, `nft -f`) is required by `docker.service` through a drop-in, so if the ruleset does not load, Docker and the engine do not start and the worker never becomes ready. The bootstrap does not enable Ubuntu's `nftables.service`, whose default config starts with `flush ruleset`.
- **The wire format.** `Job` gets `network: Network`, required, no serde default:
  - `Network::None`, or `Network::Allow { hosts: Vec<String> }`.
  - A host is a lowercase DNS name: ASCII letters, digits, `-` and `.`, at most 253 characters, labels of 1 to 63, no wildcard, no IP literal, no trailing dot, at most 32 hosts **[call]**. One function in `job.rs` checks it; the proxy only compares bytes against a token's hosts, so there is one validator.
  - Port 443 only, through CONNECT.
  - `ContainerSource::DockerContext` becomes `DockerContext { path, network: Network }` **[call]**: the build steps' list, separate from the run list. `Image` has none.
- **Tokens [call].** Claims: job id, attempt, hosts, expiry (job timeout plus 5 minutes). Not bound to a worker: a leaked token gives only its own hosts until it expires, and binding would make the bootstrap know Buildpool's worker names. Encoded as base64url JSON plus an Ed25519 signature. The run token reaches the exec as `HTTPS_PROXY` and `https_proxy` (`http://buildpool:<token>@<proxy>`) through a Dagger secret, never a plain env variable. The build token reaches `dockerBuild` as the predefined `HTTPS_PROXY` build argument, which BuildKit leaves out of the cache key and the image history **[guess for Dagger's dockerBuild, verified in E5]**. A job that sets any `*_PROXY` variable itself is refused at submit.
- **Keys [call].** The controller's signing key is an Ed25519 PKCS#8 PEM file (mode 0600), made with `openssl genpkey -algorithm ed25519`; workers get the public key (`openssl pkey -pubout`). No keygen code.
- **The proxy [call].** CONNECT to `host:443` only, with a `Proxy-Authorization` token. The host must equal one of the token's hosts. It resolves the host itself and refuses any address that is not global (loopback, private, link-local including `169.254.169.254`, CGNAT `100.64.0.0/10`, unique-local and the documentation ranges). It reads the TLS ClientHello and requires the SNI to equal the host (an encrypted ClientHello's outer name never matches, so ECH is refused too). It parses the request with `httparse` and the ClientHello with rustls' `Acceptor`, so it has no hand-written parser. `GET /attest` answers the public key's SHA-256 fingerprint. The proxy runs as a fixed system user, `buildpool-egress`, and nftables drops that user's traffic to the same non-global ranges, so a resolver bug cannot reach the metadata address.
- **The probe [call].** After `Session::open` (`engine.rs:478`), before the job: one exec in a pinned `busybox@sha256:…` image with a cache-busting nonce (a cached probe proves nothing). It finds the gateway with `ip route` and checks that the engine API (`<gateway>:1234`), the metadata address (`169.254.169.254:80`), the internet (`1.1.1.1:443`) and DNS all fail, and (from E5) that `<gateway>:3128/attest` returns the controller's key fingerprint. Any other result fails the connect with `worker <name> does not isolate jobs: <check>`. The connect loop already backs a failing worker off for 5 s and tries the others (`engine.rs:390-400`), so the job waits for an isolating worker or fails at its slot deadline with the reasons (`engine.rs:444`).
- **The Mac provider [call].** A Colima engine fails the probe, so after N2 Mac workers take no jobs until Colima gets the same enforcement (question Q3).
- **Binary distribution (owner's call, recommended).** `buildpool-egress` ships as a release asset built by a workflow on an owner-made tag `egress-v*`, with a build provenance attestation, in an immutable GitHub release. The bootstrap downloads the asset over HTTPS and checks a SHA-256 written in the bootstrap itself, so a new release is a reviewed bootstrap change. Fallback: `cargo install --locked` from the tag at boot (needs a toolchain on every worker and slows boot).

## Global constraints

- At most 6 files per PR, `Cargo.lock` included. Files stay at 800 code lines or fewer; the counts below are code lines at `741c901` with an estimate after the change. No PR needs a split.
- No staging: every type, function, field and variant lands in the PR whose non-test path uses it, and each PR names that live caller. Tests run in under 1 s, use no network (loopback listeners and a fake resolver only) and never sleep.
- Rust builds and tests run on the EC2 test worker that `AGENTS.local.md` names, never on the Mac, and in CI. Before the push: `cargo fmt --all --check`, `cargo clippy --locked --workspace --all-targets --all-features -- -D warnings`, `cargo clippy --locked -p buildpool --no-default-features --all-targets -- -D warnings`, `cargo test --locked --workspace --all-features`, `cargo test --locked -p buildpool --no-default-features`. CI also runs docs, cargo-deny and crate age.
- New crates (`ed25519-dalek`, `httparse`, `base64`) must be at least 7 days old and pass `deny.toml`; a failure stops the PR, it never adds an exception. `ed25519-dalek` and its curve crates stay behind the `engine` feature, so a client-only build (foreman, `default-features = false`) pulls none of them: `cargo tree -p buildpool --no-default-features -e normal | rg -c 'dalek|ed25519'` prints `0`.
- Shell scripts pass `shellcheck` (CI from N0). A workflow change passes `uvx zizmor .` with no findings and is pushed with `workflows:write`.
- `AGENTS.local.md` is never committed, and nothing in the repository names the test worker, an instance, an account or a profile.
- Workers that need GitHub facts use the warden token form; nothing uses the owner's `gh` login.

## PR table

| # | Title (≤60) | Files | Depends on | Review | Deploys to |
|---|---|---|---|---|---|
| N0 | Keep jobs off the engine API and instance metadata | 4 | none | **W tier: one Opus exact-head review** | test worker now; every worker before foreman's phase 1 release |
| N1 | Require a network policy on every job | 6 | U1 merged (base) | normal | controller, only with E6 (see Rollout) |
| N2 | Refuse workers that do not isolate jobs | 5 | N0, N1 | normal | with N1 |
| E1 | Add the egress proxy | 6 | none | normal | none (binary) |
| E2 | Fuzz the egress proxy's input handling | 4 | E1 | normal | none |
| E3 | Release the egress proxy as a signed asset | 2 | E1, owner call Q1 | normal, zizmor | none |
| E4 | Run the egress proxy on workers | 3 | N2, E3 | **W tier: one Opus exact-head review** | workers, any time after N2 |
| E5 | Sign per-job egress tokens in the controller | 6 | E1, N2 | normal | controller, with N1 |
| E6 | Let jobs and the CLI list the hosts they may reach | 4 | E5 | normal | controller, with N1 |

Phase 1 of foreman waits only on N0. Phase 2 waits on all nine, deployed.

---

## Per-PR detail

### N0: Keep jobs off the engine API and instance metadata (fm-oj7pc.11, P0)

**Goal:** from inside a job, the engine API, the worker's own services, the instance metadata address and the tailnet are unreachable. Internet access stays, because foreman's phase 1 checks need crates.io. No Rust change.
**Live caller:** the bootstrap is the worker's user data, and is applied to the test worker over SSM.

**Files:**
- Create `ops/worker/bootstrap.sh` (~90):
  - Install `docker.io` and `nftables` (apt, retries), and enable the SSM agent as the current bootstrap does.
  - Write `/etc/buildpool/buildpool.nft`, starting with `destroy table inet buildpool` so a reload replaces it:
    - `chain input { type filter hook input priority filter - 10; iifname "dagger0" ct state established,related accept; iifname "dagger0" meta l4proto { tcp, udp } th dport 53 accept; iifname "dagger0" counter drop }`. DNS stays for now, as jobs still have internet; N2 drops it.
    - `chain forward { type filter hook forward priority filter - 10; iifname "dagger0" ip daddr 169.254.169.254 counter drop; iifname "dagger0" ip6 daddr fd00:ec2::254 counter drop; iifname "dagger0" ip daddr 100.64.0.0/10 counter drop; iifname "dagger0" oifname "tailscale0" counter drop }`.
    - `chain loopback { type filter hook prerouting priority raw; iifname != "lo" ip daddr 127.0.0.0/8 counter drop }`.
    - A `drop` in any base chain is final, so Docker's and the CNI plugin's own rules (iptables-nft) cannot let these packets through.
  - Write `buildpool-firewall.service` (oneshot, `RemainAfterExit=yes`, `ExecStart=/usr/sbin/nft -f /etc/buildpool/buildpool.nft`, `Before=docker.service`) and a `docker.service.d/buildpool.conf` drop-in with `Requires=` and `After=` on it.
  - `docker rm -f dagger-engine` if present, then `docker run -d --name dagger-engine --privileged --network host --restart unless-stopped -v dagger-engine-cache:/var/lib/dagger registry.dagger.io/engine:v0.21.12@sha256:<digest> --addr tcp://127.0.0.1:1234 --network-name dagger --network-cidr 10.87.0.0/16`. The digest is read once on the test worker and written in the script **[call]**. The flag names are checked against the engine's `--help` there **[guess]**.
- Modify `.github/workflows/ci.yml`: a `shellcheck` job (`shellcheck -x ops/worker/*.sh`, the runner's preinstalled shellcheck, `timeout-minutes`, `persist-credentials: false`).
- Modify `README.md` (`:58`, `:60`): workers are bootstrapped with `ops/worker/bootstrap.sh`; the engine listens only on the worker's loopback; the Tailscale transport serves it with `tailscale serve` restricted to the submitter.
- Modify `DESIGN.md`: a "Job isolation on workers" paragraph under Worker providers: the engine API is never reachable from a job; metadata needs `HttpTokens=required` and hop limit 1 and is also dropped; full deny-all and the allowlist follow (this plan).

**Tests:** no Rust tests. `shellcheck` in CI.

**Acceptance on the test worker (evidence in the PR body, then in foreman's item):**
1. Before applying N0, from a job (`buildpool run --image curlimages/curl@sha256:<digest> -- sh -c '…'`): record whether `<gateway>:1234` (gateway from `ip route`) accepts a connection. This settles the design report's **[guess]**.
2. Apply N0 over SSM and restart the worker. `nft list table inet buildpool` shows the table, and `ss -ltn` shows the engine only on `127.0.0.1:1234`.
3. From a job:
   - `curl -sS -m3 http://<gateway>:1234/` fails to connect (exit 7 or 28), and so do `<gateway>:22` and `127.0.0.1:1234`.
   - `curl -sS -m3 -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 60' http://169.254.169.254/latest/api/token` fails to connect, and the IMDS rule's counter went up. That records "dropped by nftables", not "blocked by hop limit". A non-zero exit with an HTTP status does not pass.
   - `curl -sS -m10 https://index.crates.io/config.json` succeeds: phase 1 still works.
4. The controller still runs a normal job through the SSM transport.
5. After `systemctl restart docker` and after a reboot, steps 2 and 3 still hold.
6. Stop the test worker with its EBS cache intact.

**Note:** this is the fix the phase 1 release waits on. foreman's release precondition 6 (the metadata probe) stays; question Q6 asks to add the engine API probe there.

### N1: Require a network policy on every job (fm-oj7pc.2)

**Goal:** every submission says what network its job needs, and a client that does not say gets a readable refusal instead of a guess.
**Live caller:** `submit` (`server.rs:229-238`) and the CLI's `run` (`main.rs:383`).

**Files:**
- Modify `crates/buildpool/src/job.rs` (57 → ~120): `pub enum Network { None, Allow { hosts: Vec<String> } }` (serde `tag = "kind"`, kebab-case, `deny_unknown_fields`), the required `network` field on `Job`, `DockerContext { path, network }`, and `Network::validate`, the one host check (see Decisions). Tests in a `#[cfg(test)]` module.
- Modify `crates/buildpool/src/engine.rs` (471 → ~480): `prepare` (`engine.rs:97-131`) validates both networks and refuses `Allow` with "this Buildpool cannot give jobs network yet: it has no egress signing key". E5 makes that refusal depend on the config.
- Modify `crates/buildpool/src/controller/server.rs` (440 → ~455): `submit` and `put_config` take `Result<Json<T>, JsonRejection>` and map a rejection to `400 {"error": <rejection text>}` through `invalid`, so a missing field reads "missing field network" in the client's error instead of "controller request failed".
- Modify `crates/buildpool/src/controller/database.rs` (542 → ~560): `claim` marks a job whose stored spec no longer parses as failed, with "this job was stored by an older Buildpool and has no network policy; submit it again", and goes on to the next one, instead of returning the error to `schedule`. The test fixture (`database.rs:548`) gets `network: Network::None`.
- Modify `crates/buildpool-cli/src/main.rs` (475 → ~478): `run` sends `Network::None` (and a `None` build network for `--docker-context`, `main.rs:387`, `:406`). E6 adds the flags.
- Modify `crates/buildpool/src/dagger.rs` (357 → ~357): the `DockerContext { path, .. }` pattern (`dagger.rs:172`). The build network is not applied until E5; in N1 only `None` is accepted.

The README paragraph on the `network` field goes in N2, which is where `None` becomes true.

**Tests:** `a_job_without_network_is_refused` (serde), `network_none_and_allow_round_trip`, `a_host_with_a_wildcard_port_ip_or_uppercase_is_refused`, `more_than_32_hosts_are_refused`, `an_allow_job_is_refused_without_egress`, `a_malformed_submission_gets_a_json_400_with_the_reason` (router test, no engine), `a_stored_job_without_network_fails_and_the_scheduler_goes_on` (SQLite in a temp dir).
**Verify:** CI green; the per-PR set on the test worker. No EC2 run: nothing on the worker changes.

### N2: Refuse workers that do not isolate jobs (fm-oj7pc.2)

**Goal:** `None` is true: the worker drops all job traffic, and the controller runs a job only on a worker that just proved it.
**Live caller:** `connect` (`engine.rs:450-485`) calls the probe for every job.

**Files:**
- Modify `ops/worker/bootstrap.sh` (~90 → ~95): input from `dagger0` keeps only `established,related` (DNS goes); forward gets `iifname "dagger0" counter drop` after the N0 rules.
- Modify `crates/buildpool/src/dagger.rs` (357 → ~410): `Session::probe(&self, platform) -> Result<()>`: one `withExec` in the pinned busybox image with a nonce env, running a fixed script that prints one `name=ok|reached` line per check; `fn judge(output) -> Result<()>` is the pure part.
- Modify `crates/buildpool/src/engine.rs` (~480 → ~486): `connect` calls `session.probe` after `Session::open`; its time counts in `connection_ms`.
- Modify `DESIGN.md`: the deny-all rule, the probe and that Mac workers take no jobs until Colima enforces the same.
- Modify `README.md`: the job's required `network` field and the 400 for a job without it; a worker must run the repository's bootstrap; the probe's refusal reason; Mac workers.

**Tests (pure, on `judge`):** `a_probe_with_every_check_failed_to_connect_passes`, `a_probe_that_reached_the_internet_refuses_the_worker`, `a_probe_that_reached_the_engine_api_or_metadata_refuses_the_worker`, `a_probe_with_missing_or_extra_lines_refuses_the_worker`.
**Acceptance on the test worker:** reapply the bootstrap. A `None` job: `curl https://example.com`, `curl https://index.crates.io/config.json`, `nslookup example.com`, the metadata PUT and `<gateway>:1234` all fail. A worker with the table deleted (`nft delete table inet buildpool`) is refused with `does not isolate jobs: internet`, then reload and stop the worker. Record the probe's time.

### E1: Add the egress proxy (fm-oj7pc.2)

**Goal:** a small proxy binary that lets a job reach exactly the hosts its token lists.
**Live caller:** `buildpool-egress serve` (`main.rs`).

**Files:**
- Modify `Cargo.toml` (workspace): add `crates/buildpool-egress` to `members`, plus the new workspace dependencies.
- Modify `Cargo.lock`.
- Create `crates/buildpool-egress/Cargo.toml`: features `default = ["proxy"]`, `proxy = [tokio, rustls, httparse, clap]`; `ed25519-dalek` (with `pkcs8`, `pem`), `base64`, `serde`, `serde_json` always. `[[bin]] required-features = ["proxy"]`. `indexing_slicing = "deny"` for this crate (it parses untrusted input).
- Create `crates/buildpool-egress/src/lib.rs` (~120): `Claims`, `verify(token, &VerifyingKey, now) -> Result<Claims>` (signature, expiry), `Claims::allows(host)`, the key fingerprint.
- Create `crates/buildpool-egress/src/proxy.rs` (~260): accept, parse the request with `httparse`, `GET /attest`, CONNECT `host:443` with a valid token for that host, resolve through an injected `Resolve` trait (`tokio::net::lookup_host` in production), refuse non-global addresses, reply `200`, read the ClientHello through rustls' `Acceptor`, require SNI == host, connect, forward the buffered bytes, then copy both ways. Limits: 8 KiB request head, 10 s to the ClientHello, a connection cap **[call: 256]**.
- Create `crates/buildpool-egress/src/main.rs` (~50): `serve --listen <addr> --public-key <pem>`.

**Tests (loopback listeners, a fake resolver, tokens signed in the test with a test key):** `a_valid_token_reaches_its_host`, `a_host_not_in_the_token_is_refused`, `an_expired_token_is_refused`, `a_tampered_token_is_refused`, `a_port_other_than_443_is_refused`, `a_host_resolving_to_a_private_or_metadata_address_is_refused`, `an_sni_other_than_the_host_is_refused`, `a_request_other_than_connect_or_attest_is_refused`, `an_oversized_request_head_is_refused`, `attest_returns_the_key_fingerprint`.
**Verify:** CI green; the per-PR set on the test worker. `cargo tree -p buildpool --no-default-features -e normal` is unchanged (the client does not depend on this crate).

### E2: Fuzz the egress proxy's input handling (fm-oj7pc.2)

**Goal:** the request handling and the token decoding take untrusted bytes, so they get fuzz targets, as the owner's Rust rules ask.
**Live caller:** `cargo fuzz run` (the fuzz crate is excluded from the workspace).

**Files:** create `fuzz/Cargo.toml` (its own `[workspace]` table, as `cargo fuzz init` writes it, so the root workspace is unchanged; `libfuzzer-sys`; path dependency on `buildpool-egress`), `fuzz/Cargo.lock`, `fuzz/fuzz_targets/request_head.rs`, `fuzz/fuzz_targets/token.rs`.
**Verify:** on the test worker, `cargo +nightly fuzz run <target> -- -max_total_time=300` for each target finds nothing; the PR body records the run counts.

### E3: Release the egress proxy as a signed asset (owner's call Q1)

**Goal:** workers install a binary built by GitHub Actions from a tag the owner made, with provenance, so no toolchain runs at boot.
**Live caller:** the owner's tag `egress-v<version>`; E4's bootstrap downloads the asset.

**Files:**
- Create `.github/workflows/release-egress.yml`: on `push` of tags `egress-v*` only; `contents: write`, `id-token: write`, `attestations: write` for that job alone; pinned actions; `cargo build --locked --release -p buildpool-egress --target x86_64-unknown-linux-gnu` on `ubuntu-24.04` (the workers' Ubuntu); `actions/attest-build-provenance`; a release with the binary and its `.sha256`. `zizmor` reports nothing.
- Modify `README.md`: how a release is cut (owner only) and how to check it (`gh attestation verify`).

**Owner steps:** turn on immutable releases for the repository; cut the first tag.

### E4: Run the egress proxy on workers (fm-oj7pc.2)

**Goal:** every worker runs the proxy on the gateway, reachable from jobs only on port 3128, and itself unable to reach private or metadata addresses.
**Live caller:** the bootstrap.

**Files:**
- Modify `ops/worker/bootstrap.sh` (~95 → ~140): a `buildpool-egress` system user; download the release asset at the pinned version and check the SHA-256 written in the script; the public key from a user-data variable (`BUILDPOOL_EGRESS_PUBLIC_KEY`, PEM) written to `/etc/buildpool/egress.pub`; `buildpool-egress.service` (`User=buildpool-egress`, `NoNewPrivileges`, `ProtectSystem=strict`, `PrivateTmp`, `CapabilityBoundingSet=` empty, `After=` the engine, listening on `10.87.0.1:3128`); nftables input `iifname "dagger0" ip daddr 10.87.0.1 tcp dport 3128 accept` before the drop; an output chain dropping `meta skuid "buildpool-egress"` traffic to loopback, private, link-local, CGNAT and unique-local ranges.
- Modify `README.md`, `DESIGN.md`: the proxy, its user and its limits.

**Acceptance on the test worker:** the service is active; `curl http://10.87.0.1:3128/attest` from a job prints the fingerprint; a CONNECT without a token gets `407`; as the `buildpool-egress` user, `curl -m3 http://169.254.169.254/` fails.

### E5: Sign per-job egress tokens in the controller (fm-oj7pc.2)

**Goal:** an `Allow` job gets a token for its hosts and the proxy address in its environment, and its Docker build gets one for the build list.
**Live caller:** `Session::execute` (`dagger.rs:134-257`) for `Allow` jobs.

**Files:**
- Modify `crates/buildpool/Cargo.toml`: `buildpool-egress = { path = "../buildpool-egress", default-features = false, optional = true }` in the `engine` feature.
- Modify `Cargo.lock`.
- Modify `crates/buildpool-egress/src/lib.rs` (~120 → ~150): `sign(&Claims, &SigningKey) -> String`, the one encoder.
- Modify `crates/buildpool/src/config.rs` (232 → ~255): `[egress]` with `signing_key` (path, read once at load, file mode 0600 checked) and `proxy` (default `http://10.87.0.1:3128`).
- Modify `crates/buildpool/src/engine.rs` (~486 → ~500): `prepare` accepts `Allow` when `[egress]` is set and refuses any `*_PROXY` env key (any case); the token is signed per attempt.
- Modify `crates/buildpool/src/dagger.rs` (~410 → ~455): the run token as a secret (`secret(uri: "env://…", cacheKey: <sorted hosts>)` from the per-job `dagger session` environment, or `setSecret` if that is not resolved there **[guess, checked on EC2]**) mounted as `HTTPS_PROXY` and `https_proxy`; the build token as `buildArgs` `HTTPS_PROXY`; the probe also checks `/attest` against the configured key's fingerprint.

**Tests:** `a_signed_token_verifies_and_round_trips_its_claims`, `an_allow_job_is_accepted_with_egress_configured`, `a_job_setting_a_proxy_variable_is_refused`, `a_signing_key_readable_by_others_is_refused`, `the_probe_refuses_a_worker_with_another_key`, `debug_output_never_shows_a_token` (the token is never in `Debug`, logs or error text).
**Acceptance on the test worker:** with a key pair, an `Allow { hosts: ["index.crates.io"] }` job reaches `https://index.crates.io/config.json` and not `https://example.com`; the metadata address and `<gateway>:1234` still fail; a Docker context with `RUN curl -fsS https://index.crates.io/config.json` builds with that build list and fails without it; **building the same context twice with two different tokens hits the cache the second time** (else question Q4); a non-fresh `Allow` job run twice with the same hosts hits the exec cache.

### E6: Let jobs and the CLI list the hosts they may reach (fm-oj7pc.2)

**Goal:** the CLI and the example config expose the allowlist.
**Live caller:** `buildpool run --allow-host`.

**Files:**
- Modify `crates/buildpool-cli/src/main.rs` (~478 → ~492): `--allow-host HOST` (repeatable) for the run list and `--build-allow-host HOST` for the Docker build list; none means `Network::None`.
- Modify `buildpool.example.toml`: an `[egress]` table.
- Modify `README.md`: the flags, the key setup with `openssl`, the probe.
- Modify `DESIGN.md:72`: network isolation is covered, and how.

**Tests:** `allow_host_flags_build_an_allow_list`, `no_flags_mean_no_network`.
**Acceptance on the test worker:** foreman phase 1's acceptance list for U2: `curl https://example.com` fails with `None`, `curl https://index.crates.io` succeeds with `--allow-host index.crates.io`, and the metadata address fails in both. Then `cargo fetch --locked` of a small lockfile with `--allow-host index.crates.io --allow-host static.crates.io` and an empty cargo cache succeeds.

## Rollout

1. **N0 now**, on the test worker, then on every worker before foreman's phase 1 release. It changes nothing for jobs that need the internet.
2. **E4 on workers any time after N2**: the proxy is idle until tokens arrive.
3. **The controller goes from "no network field" to "required field" in one step, at a commit with N1 to E6**, together with workers running N2 and E4. Deploying N1 alone would run `None` jobs on workers that still give them internet.
4. A foreman pinned before U2 then gets a 400 and runs its checks on the Mac, logged (foreman's phase 1 fallback). So step 3 waits until foreman's phase 2 re-pin, which sends `Allow` with its `[permissions] network` list for checks and its image hosts for the Docker build, is released. Recommended order: foreman phase 2's re-pin PR merges against this commit, then the Buildpool controller and foreman release together.
5. Stop the test worker after each EC2 check, with its EBS cache intact.

## EC2 access (owner's call Q2)

Every EC2 check uses the test worker that `AGENTS.local.md` names. N0 to N2 and E4 need SSM `SendCommand` and `StartSession` on that instance, and EC2 `DescribeInstances`, `StartInstances` and `StopInstances` on it. A clean launch from the bootstrap (recommended once, before more workers) also needs `RunInstances`, `TerminateInstances` and `iam:PassRole` for the worker role. The Mac needs AWS CLI v2, the Session Manager plugin and the v0.21.12 `dagger` CLI. None of this blocks merging N0 or N1; it blocks their acceptance.

## Open questions

- **Q1 (owner).** Ship `buildpool-egress` as a release asset from an owner-made tag, with provenance and immutable releases (recommended), or build it at boot from the tag?
- **Q2 (owner).** Which AWS operator access may the EC2 checks use (above)? Recommended: a profile scoped to the test worker's instance and its role, plus `RunInstances` for one clean launch.
- **Q3.** Mac workers take no jobs after N2. Accept until Colima enforces the same (recommended, fail closed), or keep Mac workers for jobs that declare `None` without enforcement (not recommended: `None` would be false there)?
- **Q4.** If E5 shows that the build token changes the Docker build cache key, every job rebuilds its image. Fallback: images built by CI and pulled by digest, with no build network in Buildpool. That changes foreman's phase 1 Docker-context-only decision, so it goes back to the foreman lane.
- **Q5.** Port 443 only: `apt` over `http://` does not pass. The Ubuntu archive answers over HTTPS (`https://archive.ubuntu.com/…/Release` gave 200 on 2026-12-06), but `ubuntu:24.04` may lack `ca-certificates` **[guess]**, so foreman's Dockerfile would need a base image that has them. Recommended: keep the proxy CONNECT-only and fix it in the Dockerfile; the alternative is plain-HTTP forwarding for allowed hosts, which adds a second request path to the proxy.
- **Q6 (foreman lane).** Add to foreman's phase 1 release precondition 6 a second probe: from a job, a connection to the gateway's port 1234 fails.
- **Q7.** Tailscale transport: anyone the tailnet rules allow to reach the engine port is root on the worker. Recommended: keep it documented as `tailscale serve` restricted to the submitter's node (N0's README), and add no code.

## Not verified

- That a job can reach `10.87.0.1:1234` today (N0 acceptance step 1 settles it).
- The engine in the host namespace: the CNI bridge, masquerading and Docker's `FORWARD` policy working together (N0 acceptance; fallback in Decisions).
- The engine's `--network-name` and `--network-cidr` flags in v0.21.12.
- BuildKit's handling of the predefined proxy build arguments in Dagger's `dockerBuild`, and `secret(uri: "env://…")` resolution from the per-job session (E5 acceptance).
- The probe's time per job.
- Whether `ubuntu:24.04` has `ca-certificates` (Q5).
