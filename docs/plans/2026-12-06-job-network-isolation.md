# Job network isolation (foreman items fm-oj7pc.11 and fm-oj7pc.2)

In plain words:

1. Today a Buildpool job can reach anything the worker can reach. Its container sits on the Dagger engine's bridge, and the engine listens for API calls on every address inside its own network namespace, so a job can probably reach the engine's API at the bridge gateway. Whoever reaches that API controls a privileged engine, which means root on the worker and the worker's AWS role. A job can also reach the EC2 metadata address, the internet, and anything the worker can route to.
2. The first worker change (N0) closes the engine API, the worker's own services, the metadata address and the tailnet. It is a worker bootstrap script in this repository, and it changes nothing in the Rust code. foreman's phase 1 waits on it. Jobs keep their internet access after N0, because foreman's phase 1 checks need crates.io.
3. Then, step by step, every job gets no network by default and reaches only the hosts it lists, through an allowlisting proxy on the worker. The controller signs a short-lived token for each job's host list, and the proxy checks it. A worker that does not prove it enforces this before each job does not get the job.
4. foreman's checks need two hosts, `index.crates.io` and `static.crates.io`, to download crates into each worktree's fresh cargo cache. So "no network for every job" alone would break them. The required network field (N1) and the deny-all switch (N2) land in the repository first, with the allowlist (E1 to E6), but none of them reaches phase 1's controller or workers: they deploy together, in one switch, with a foreman that sends a host list. Until then foreman's checks keep running as phase 1 runs them.
5. It is 9 pull requests. J fixes two controller bugs and deploys to phase 1's controller now. N0 is reviewed W-tier style (one Opus review of its exact head) and merges on that review and CI; its run on the EC2 test worker is recorded on foreman item fm-oj7pc.11 before foreman's phase 1 release. Two calls are the owner's: the AWS operator access used for EC2 checks, and how the proxy binary reaches the workers (recommended: a release asset from a signed tag).

Tags: **[call]** = this planner's choice, **[guess]** = an assumption not checked. Untagged = checked in the code at `741c901` (U1's head, [#2](https://github.com/pecheriere/buildpool/pull/2)), in Dagger v0.21.12's source by the plan's first review, or a ruling of the foreman controller (2026-12-06). File and line references are at `741c901`; `job.rs`, `dagger.rs`, `engine.rs`, `server.rs`, `database.rs` and `config.rs` are the same at `public-baseline` (`bc2c0da`).

## What is there today

- No Buildpool code runs on a worker. The controller reaches the engine over an SSM port forward (`aws.rs:253-316`) or Tailscale MagicDNS (`engine.rs:466-470`), and runs one local `dagger session` per job (`dagger.rs:57-120`).
- The job is one GraphQL query: the source directory, an image or a `dockerBuild` of a context (`dagger.rs:162-187`), env variables, per-worktree cache volumes (`dagger.rs:200-217`, key = source path, platform and cache name), then `withExec(args, expect: ANY)` (`dagger.rs:227-230`). `withExec` has no network option in v0.21.12 (`ContainerWithExecOpts` has none), and `dockerBuild` takes `buildArgs` and `secrets` (`DirectoryDockerBuildOpts`). `secret(uri, cacheKey)` exists; `setSecret` has no cache key.
- The worker bootstrap used so far lives outside this repository. It runs the engine as `docker run --privileged -p 127.0.0.1:1234:1234 registry.dagger.io/engine:v0.21.12 --addr tcp://0.0.0.0:1234`. The launch sets `HttpTokens=required` and `HttpPutResponseHopLimit=1`.
- The engine's job network is a CNI bridge, `dagger0`, `10.87.0.0/16`, gateway `10.87.0.1`, with the `bridge` (`ipMasq`), `firewall` and `dnsname` plugins. Its dnsmasq runs with `interface=dagger0` and `except-interface=lo` but without `bind-interfaces`, so it binds the wildcard `:53`. The engine picks its iptables backend at start: legacy if `/proc/net/ip_tables_names` exists, nft otherwise. `--network-name` and `--network-cidr` exist; `--addr` adds a listener to the engine's default unix socket. Every `withExec` and every `RUN` step of a `dockerBuild` runs on this bridge.
- The API refuses bad submissions with JSON `{"error": …}` (`server.rs:157-177`), except a body that does not deserialize: axum's `Json` extractor answers that itself (`submit`, `server.rs:229-238`; `put_config`, `server.rs:291-294`), and the client then shows only `controller request failed` (`client.rs:65-75`).
- A stored job that no longer deserializes stops the scheduler: `claim()` parses the stored spec and request with `?` (`database.rs:347-348`) and `schedule` returns the error (`server.rs:406`).

## Does foreman's phase 1 need network inside a job?

Yes, two hosts, and nothing else.

- Each check is `cargo … --locked` (foreman's `foreman.toml` `checks`), not `--offline`. Its `CARGO_HOME` is a Buildpool cache volume (`/bench-cache/cargo-home` in the pilot launcher), and the cache key includes the source path (`dagger.rs:201-203`). Every foreman run uses a new worktree path, so the first check of every run starts with an empty cargo home and downloads every crate the lockfile names. foreman's own `cargo fetch` fills foreman's cargo home on the Mac, which the job never sees.
- foreman already runs these checks on the Mac under srt with network only to its `[permissions] network` default: `index.crates.io`, `static.crates.io`, `crates.io`, `static.rust-lang.org`. So the test suite needs no other host. Cargo's sparse index names `static.crates.io` as its download host (`https://index.crates.io/config.json`, checked 2026-12-06).
- The image build (foreman's Docker context, phase 1 PR F) needs many hosts at `dockerBuild` time: the Ubuntu archive, `apt.postgresql.org`, `static.rust-lang.org`, GitHub release downloads, `nodejs.org`, PyPI and npm **[guess, from F's planned Dockerfile]**. The build is cached and reruns only when the context changes.
- Phase 2 agent commands need the same crates.io hosts, and the runner's crate additions need the index.

So deny-all for every job breaks every foreman check on a cold cache: cargo fails, the job ends with an exit code, and phase 1 counts that as a failed check, not as a fallback. That is why the network policy is a required field (N1) and why deny-all deploys only with the allowlist.

## Each part against the simpler default (deny-all for every job)

| Part | What breaks or is lost without it | Verdict |
|---|---|---|
| Firewall on the worker (nftables, outside the job) | Nothing is enforced at all. It *is* the deny-all. | Keep. N0 takes the urgent half (engine API, host services, metadata, tailnet), N2 the rest. |
| Allowlisting proxy (`buildpool-egress`) | No job reaches any host. foreman's checks on a cold cargo cache fail (above), its Docker context cannot build, and phase 2 cannot move agent commands. The alternatives are worse: an IP allowlist in nftables opens whole CDNs (crates.io and GitHub sit behind shared CDN addresses, which rotate), and a shared writable crate cache breaks the cache trust boundary (`DESIGN.md:58`). A trusted read-only crate seed would cover most runs but not a lockfile change; it can come later. | Keep, after deny-all. |
| Signed per-job tokens | The proxy cannot tell jobs apart: they all come from `dagger0`, and Buildpool never learns their addresses. Without a credential every job, including a `None` job, gets the proxy's whole list, so `None` would be false. A per-job secret pushed to the worker needs a worker agent (rejected: no Buildpool code runs there). An Ed25519 signature needs only the public key on the worker, so the worker holds no secret. | Keep. HMAC would put a signing secret on every worker. |
| Per-session probe | The controller cannot know that a worker enforces anything: the firewall lives in the bootstrap, outside Buildpool's code. A worker started from an older bootstrap, a flushed ruleset, a hand-started engine or a Mac engine would run a `None` job with open network, silently. Checking once at readiness would miss changes during the worker's life. Cost: one cached-image exec per job **[guess: under 1 s]**, measured in the attempt timings. | Keep, per session. |
| Required `Job.network` | A default must exist. Default `None`: a client that predates it (foreman phase 1) gets deny-all, its checks fail with exit codes and count as real failures. Default open: isolation is opt-in, which defeats it. Required: an old client gets a 400 with the reason (J) and foreman falls back to the Mac, logged. | Keep. N1. |
| Build-step network | Without it, `RUN` steps of a `dockerBuild` have no network, and foreman's Docker context (phase 1 PR F) cannot install anything. The alternatives: an operator-wide build list (any job's Dockerfile could reach it, even a `None` job), the job's own run list (the design report's pick; every check would then reach GitHub and PyPI too, an easy exfiltration path), or prebuilt images pulled by digest (the engine pulls in the host namespace, outside the firewall; needs a registry and changes phase 1's Docker-context-only decision). | Keep, as its own list next to the run list **[call]**. Fallback if the build cache test fails: prebuilt images (question Q4). |
| Fuzz targets for the proxy (was E2) | Nothing that this plan writes parses bytes by hand: `httparse`, rustls' `Acceptor`, `base64` and `serde_json` do, and each is fuzzed upstream. A `fuzz/` crate needs its own `Cargo.lock`, which the crate-age and cargo-deny checks do not read, so it would bring in unvetted crates. | Cut. If a later change adds a hand-written parser, it adds a fuzz target and extends both checks to the fuzz lockfile in the same PR. |

## Decisions this plan makes

- **Mechanism A.** The engine runs in the worker's host network namespace (`--network host`) and listens only on `127.0.0.1:1234`. An nftables table `inet buildpool`, loaded at boot before Docker, filters `dagger0`. Allowed traffic goes through `buildpool-egress`, a CONNECT-only proxy on the gateway address. The rejected mechanisms, from the design review: a per-job agent that pushes rules (one slot per engine), a Dagger fork with a per-exec "no network" mode, and `unshare` inside the exec (enforcement inside the container).
- **N0 is the engine in the host namespace [call].** Binding `127.0.0.1` inside the engine's own namespace does not work with Docker's `-p` (it forwards to the container address, not its loopback). In the host namespace the listener on `127.0.0.1` refuses connections to `10.87.0.1`, and the input rule rejects anything else from `dagger0`, including packets addressed to `127.0.0.1` if `route_localnet` is ever on. This is the layout mechanism A needs anyway, so nothing in N0 is redone later. `--addr` adds a TCP listener to the engine's default unix socket, which stays inside the engine container's filesystem, out of every job's reach. **If the engine cannot run in the host namespace, N0 is re-planned.** The SSM forward (`aws.rs:273-276`, `portNumber`) and `tailscale serve` keep working unchanged.
- **What the host namespace changes on the worker [call].**
  - *DNS.* The engine's dnsmasq binds the wildcard `:53`, which collides with systemd-resolved's stub listener on `127.0.0.53` and `127.0.0.54` in the same namespace. The bootstrap turns the stub off (`DNSStubListener=no`) and points `/etc/resolv.conf` at `/run/systemd/resolve/resolv.conf`, so the host resolves through the VPC resolver directly. dnsmasq answers only on `dagger0` (`interface=dagger0`).
  - *Docker networking off.* `/etc/docker/daemon.json` is `{"iptables": false, "ip6tables": false, "bridge": "none"}`. Docker then writes no rules and makes no `docker0`, so its `FORWARD` drop policy (in whichever iptables backend it picks) cannot disagree with the backend the engine picks, a mismatch that could cut jobs off the internet on some boots and not others. Only the engine runs under Docker, on the host network, and `dagger0` is the only job network. `net.ipv4.ip_forward=1` is set in `/etc/sysctl.d` because Docker no longer sets it.
  - *Engine-side fetches widen.* Whatever the engine fetches itself runs in the host namespace, outside the `dagger0` rules: image pulls (`FROM`, `container.from()`) and a Dockerfile's `ADD <url>`. Such a fetch can reach the worker's loopback services, the VPC, the tailnet and a metadata `GET` (IMDSv2 needs a `PUT` for its token, so a bare `GET` gets `401`). Only an authenticated submitter chooses these URLs. N0's `DESIGN.md` paragraph records it; closing it needs a pull-through registry and is not in this plan.
- **One self-contained bootstrap [call].** `ops/worker/bootstrap.sh` is EC2 user data and also reapplies over SSM: it writes the nftables file, the systemd units, the Docker and resolved drop-ins from heredocs, so nothing else has to reach the worker. It holds no account, instance, subnet or profile ids. Its order is fixed:
  1. Create the `buildpool-egress` system user (`useradd --system`, if missing: the nftables `skuid` rule needs it when the file loads), then write every file (nftables, `buildpool-firewall.service`, the `docker.service` drop-in, `daemon.json`, the resolved drop-in, the sysctl file) before any package install, because apt starts Docker as soon as it installs it.
  2. Install `docker.io` and `nftables` (apt, retries); enable the SSM agent as the current bootstrap does.
  3. `nft -c -f /etc/buildpool/buildpool.nft` (a syntax check that changes nothing), `systemctl daemon-reload`, `systemctl enable buildpool-firewall`, `systemctl restart buildpool-firewall`, `sysctl --system`, `systemctl restart systemd-resolved`, `systemctl restart docker`. `enable --now` would not do: the oneshot unit has `RemainAfterExit=yes`, so on a reapply it is already active and `--now` loads nothing. The restart re-runs `nft -f`, and the `Requires=` drop-in restarts Docker with it; if the restart fails, Docker stays down, which is fail closed.
  4. Replace the engine container, keeping the `dagger-engine-cache` volume.
- **Reapply only on an idle worker, and fail closed [call].** Replacing the engine kills its running jobs. `PUT /v1/config` answers 409 while any job is queued, scheduling, running or cancelling (`database.rs:273-275`, `server.rs:297-305`), so the controller has no per-worker drain: the lease check that skips a draining worker (`worker_state.rs:32`) has no operator path to set it. The order for a worker named in the config is: pause the submitters, wait until no job is active, `PUT` the config without that worker, reapply the bootstrap, `PUT` the config with the worker back. For a worker in a fleet (`AwsFleet`), which cannot be removed one instance at a time, never reapply in place: update the launch template, pause the submitters, terminate the idle instances and let the ASG relaunch them from the new bootstrap. The script runs with `set -Eeuo pipefail` and an `EXIT` trap that checks `$?`; on a failure the trap starts with `set +e`, runs `docker rm -f dagger-engine || systemctl stop docker.socket docker.service`, and never aborts itself. Security holds on a failed apply because the firewall unit is a requirement of Docker: if the ruleset is not loaded, Docker and the engine do not run. `nft -f` loads the file atomically, so a failed load keeps the previous ruleset. The workers are Ubuntu 24.04 **[call]**, because `destroy table` needs nft 1.0.8 or later; N0's acceptance records `nft --version`.
- **If the resolver changes [call].** The proxy user's DNS rule holds the resolver addresses written at bootstrap. If the VPC resolver's address changes, the proxy cannot resolve, so the proxy cannot resolve. The probe still passes; jobs fail at name resolution through the proxy until the bootstrap is reapplied; nothing opens.
- **Fail closed at boot.** `buildpool-firewall.service` (oneshot, `nft -f`) is required by `docker.service` through a drop-in, so if the ruleset does not load, Docker and the engine do not start and the worker never becomes ready. The bootstrap does not enable Ubuntu's `nftables.service`, whose default config starts with `flush ruleset`.
- **Reject, not drop, on `dagger0` [call].** The `dagger0` rules in the input and forward chains end in `reject with icmpx admin-prohibited`. A blocked connection then fails at once with "No route to host" (Linux maps that ICMP code to `EHOSTUNREACH`), which no closed port, missing listener or hop-limit loss produces. The probe and the acceptance checks require that signature, so they tell the firewall apart from a port that happens to be closed, and they never wait for a timeout. The loopback rule in the raw prerouting chain stays `drop` (nftables allows `reject` only in input, forward and output chains). A `drop` or `reject` in any base chain is final, so the CNI plugins' own rules cannot let these packets through.
- **The wire format.** `Job` gets `network: Networks`, required, no serde default:
  - `Networks { run: Network, build: Network }`, both required. `run` applies to the `withExec`; `build` applies to the `RUN` steps of a `DockerContext` build **[call]**. `ContainerSource::DockerContext(PathBuf)` is unchanged.
  - `Network::None`, or `Network::Allow { hosts: Vec<String> }`.
  - A job with an `Image` source and `build: Allow` is refused at submit: it has no build step.
  - A host is a lowercase DNS name: ASCII letters, digits, `-` and `.`, at most 253 characters, labels of 1 to 63, no wildcard, no IP literal, no trailing dot; at most 32 hosts and at most 2 KiB of host names in total per list **[call]**. One function in `job.rs` checks it; the proxy only compares bytes against a token's hosts, so there is one validator.
  - Port 443 only, through CONNECT.
- **Tokens [call].** Claims: job id, attempt, hosts, expiry (job timeout plus 5 minutes). Not bound to a worker: a leaked token gives only its own hosts until it expires, and binding would make the bootstrap know Buildpool's worker names. A token is `<base64url(claims JSON)>.<base64url(Ed25519 signature)>`, no padding; both alphabets are URL-safe, so the token sits in a proxy URL's password unescaped. It reaches the proxy as `Proxy-Authorization: Basic <standard base64 of "buildpool:<token>">`, which is what curl, cargo and BuildKit send for `http://buildpool:<token>@<proxy>`; the proxy decodes it, requires the user `buildpool`, and verifies the password as the token. With the 2 KiB host cap a `Proxy-Authorization` header is under 5 KiB (about 4.2 KiB worst case, and about 4.7 KiB for the whole request head), inside the proxy's 8 KiB request-head limit. The run token reaches the exec as `HTTPS_PROXY` and `https_proxy` through a Dagger secret, never a plain env variable. The build token reaches `dockerBuild` as the predefined `HTTPS_PROXY` and `https_proxy` build arguments, which BuildKit leaves out of the cache key and the image history **[guess for Dagger's dockerBuild, verified in E5]**. A job that sets any `*_PROXY` variable itself is refused at submit.
- **Keys [call].** The controller's signing key is an Ed25519 PKCS#8 PEM file (mode 0600), made with `openssl genpkey -algorithm ed25519`; workers get the public key (`openssl pkey -pubout`). No keygen code. `buildpool-egress token --key <pem> --host <host>…` signs a token by hand, for the acceptance checks.
- **The proxy [call].** CONNECT to `host:443` only, with a `Proxy-Authorization` token. The host must equal one of the token's hosts. It resolves the host itself through an injected resolver and refuses any address that is not global (loopback, private, link-local including `169.254.169.254`, CGNAT `100.64.0.0/10`, unique-local and the documentation ranges; one `is_global` function, since std's is unstable). It then connects, through an injected connector, to the address it vetted, never looking the name up again. Tests inject a fake resolver that answers a global address and a fake connector that maps it to a loopback listener; the global check is never relaxed for tests. It reads the TLS ClientHello and requires the SNI to equal the host (an encrypted ClientHello's outer name never matches, so ECH is refused too). It parses the request with `httparse` and the ClientHello with rustls' `Acceptor`, so it has no hand-written parser. `GET /attest` answers the public key's SHA-256 fingerprint. The proxy runs as a fixed system user, `buildpool-egress`, and nftables rejects that user's new connections to the same non-global ranges, except DNS to the worker's configured resolvers, so a resolver bug cannot reach the metadata address.
- **The probe [call].** After `Session::open` (`engine.rs:478`), before the job: one exec in a pinned `busybox@sha256:…` image with a cache-busting nonce (a cached probe proves nothing). It finds the gateway with `ip route` and checks, each with a 3 s limit, that the engine API (`<gateway>:1234`), the worker's SSH (`<gateway>:22`, which sshd answers when no rule stops it), the metadata token `PUT` (`169.254.169.254:80`), the internet (`1.1.1.1:443`) and DNS all fail, and (from E5) that `<gateway>:3128/attest` returns the controller's key fingerprint. Each connection check passes only with the reject signature ("No route to host"); a refused connection or a timeout fails it, because it means the rule did not answer. DNS passes only when no address comes back. Any other result fails the connect with `worker <name> does not isolate jobs: <every failing check, comma-separated>`. The connect loop already backs a failing worker off for 5 s and tries the others (`engine.rs:390-400`), so the job waits for an isolating worker or fails at its slot deadline with the reasons (`engine.rs:444`).
- **Jobs cannot reach each other [call].** All jobs share `dagger0`, and a job has `NET_RAW`, so without a rule it could spoof ARP and read another job's traffic, proxy token included. N2 adds a bridge-family rule that drops every frame forwarded between two `dagger0` ports. Frames to and from the gateway go through the bridge's input and output paths, not forward, so the proxy and DNS stay reachable. **Residual risk, recorded in N2's `DESIGN.md` text:** a job can still send ARP to the gateway itself, which no rule here stops. It can disturb the gateway's ARP table (a denial of service against other jobs) and see only ciphertext of their proxied TLS traffic; tokens are not exposed, because a job's frames to the gateway are never forwarded to another job. No ARP rule is added.
- **The Mac provider [call].** A Colima engine fails the probe, so after the switch Mac workers take no jobs until Colima gets the same enforcement (question Q3).
- **Binary distribution (owner's call, recommended).** `buildpool-egress` ships as a release asset built by a workflow on an owner-made tag `egress-v*`, with a build provenance attestation, in an immutable GitHub release. The bootstrap downloads the asset over HTTPS and checks a SHA-256 written in the bootstrap itself, so a new release is a reviewed bootstrap change. Fallback: `cargo install --locked` from the tag at boot (needs a toolchain on every worker and slows boot).

## Global constraints

- At most 6 files per PR, `Cargo.lock` included. Files stay at 800 code lines or fewer; the counts below are code lines at `741c901` with an estimate after the change. No PR needs a split.
- No staging: every type, function, field and variant lands in the PR whose non-test path uses it, and each PR names that live caller. Tests run in under 1 s, use no network (loopback listeners, a fake resolver and a fake connector only) and never sleep.
- Rust builds and tests run on the EC2 test worker that `AGENTS.local.md` names, never on the Mac, and in CI. Before the push: `cargo fmt --all --check`, `cargo clippy --locked --workspace --all-targets --all-features -- -D warnings`, `cargo clippy --locked -p buildpool --no-default-features --all-targets -- -D warnings`, `cargo test --locked --workspace --all-features`, `cargo test --locked -p buildpool --no-default-features`. CI also runs docs, cargo-deny and crate age.
- New crates (`ed25519-dalek`, `httparse`, `base64`) must be at least 7 days old and pass `deny.toml`; a failure stops the PR, it never adds an exception. No second lockfile (no fuzz crate): every crate is in the root `Cargo.lock` that those checks read. `ed25519-dalek` and its curve crates stay behind the `engine` feature, so a client-only build (foreman, `default-features = false`) pulls none of them: `cargo tree -p buildpool --no-default-features -e normal | rg -c 'dalek|ed25519'` prints `0`.
- Shell scripts pass `shellcheck` (CI from N0). A workflow change passes `uvx zizmor .` with no findings and is pushed with `workflows:write`.
- `AGENTS.local.md` is never committed, and nothing in the repository names the test worker, an instance, an account or a profile.
- Workers that need GitHub facts use the warden token form; nothing uses the owner's `gh` login.

## PR table

Listed in merge order.

| # | Title (≤60) | Files | Depends on | Review | Deploys to |
|---|---|---|---|---|---|
| J | Return JSON reasons and survive bad stored specs | 2 | none | normal | phase 1's controller (its commit is R, see Rollout) |
| N0 | Keep jobs off the engine API and instance metadata | 4 | none | **W tier: one Opus exact-head review** | test worker now; every worker and launch template before foreman's phase 1 release |
| N1 | Require a network policy on every job | 5 | J | normal | controller, at the switch only |
| E1 | Add the egress proxy | 6 | none | normal | none (binary) |
| E3 | Release the egress proxy as a signed asset | 2 | E1, owner call Q1 | normal, zizmor | none |
| E4 | Run the egress proxy on workers | 3 | N0, E3 | **W tier: one Opus exact-head review** | workers, at the switch only |
| N2 | Refuse workers that do not isolate jobs | 5 | N1, E4 | normal | controller and workers, at the switch only |
| E5 | Sign per-job egress tokens in the controller | 5 | E1, N2 | normal | controller, at the switch only |
| E6 | Let jobs and the CLI list the hosts they may reach | 4 | E5 | normal | controller, at the switch only |

Phase 1 of foreman waits only on J (its merge commit is R, the controller phase 1 runs) and N0. Phase 2 waits on N1 to E6, deployed in the switch (Rollout step 4).

---

## Per-PR detail

### J: Return JSON reasons and survive bad stored specs (fm-oj7pc.2)

**Goal:** a body that does not deserialize gets a 400 with serde's reason, and a stored job that no longer parses fails on its own instead of stopping the scheduler. Both are bugs today, so J deploys to phase 1's controller; N1's refusal of old clients then reads "missing field `network`" without another controller change.
**Live caller:** `submit` and `put_config` (`server.rs:229-238`, `:291-294`), and `schedule` (`server.rs:401-406`) through `claim`.

**Files:**
- Modify `crates/buildpool/src/controller/server.rs` (440 → ~455): `submit` and `put_config` take `Result<Json<T>, JsonRejection>` and map a rejection to `400 {"error": <rejection text>}` through `invalid`.
- Modify `crates/buildpool/src/controller/database.rs` (542 → ~565): `claim` records a job whose stored spec or request no longer parses as failed, with "this job was stored by another Buildpool version and no longer parses (<serde error>); submit it again" in the same terminal state and event `finish` writes, and claims the next queued job instead of returning the error to `schedule`.

**Tests:** `a_malformed_submission_gets_a_json_400_with_the_reason` (router test, no engine; a body without `argv` gets 400 naming `argv`), `a_malformed_config_gets_a_json_400_with_the_reason`, `a_stored_job_that_no_longer_parses_fails_and_the_scheduler_goes_on` (SQLite in a temp dir; one row's spec rewritten by SQL, the next job is claimed).
**Verify:** CI green; the per-PR set on the test worker. No EC2 run: nothing on the worker changes.

### N0: Keep jobs off the engine API and instance metadata (fm-oj7pc.11, P0)

**Goal:** from inside a job, the engine API, the worker's own services, the instance metadata address and the tailnet are unreachable. Internet access stays, because foreman's phase 1 checks need crates.io. No Rust change.
**Live caller:** the bootstrap is the worker's user data, and is applied to the test worker over SSM.

**Files:**
- Create `ops/worker/bootstrap.sh` (~120), in the order fixed in Decisions:
  - `set -Eeuo pipefail` and the `EXIT` trap that, on a non-zero `$?`, starts with `set +e` and runs `docker rm -f dagger-engine || systemctl stop docker.socket docker.service` (Decisions).
  - Before the nftables file loads: `useradd` of the `buildpool-egress` system user if missing (E4's `skuid` rule needs it when the table loads, so the user is created here, in step 1, from N0 on).
  - `/etc/buildpool/buildpool.nft`, starting with `destroy table inet buildpool` so a reload replaces it:
    - `chain input { type filter hook input priority filter - 10; iifname "dagger0" ct state established,related accept; iifname "dagger0" meta l4proto { tcp, udp } th dport 53 accept; iifname "dagger0" counter reject with icmpx admin-prohibited }`. DNS stays for now, as jobs still have internet; N2 removes it.
    - `chain forward { type filter hook forward priority filter - 10; policy drop; <rejects>; ct state established,related accept; iifname "dagger0" oifname != "dagger0" accept }`. The rejects come first, in this order, each ending `counter reject with icmpx admin-prohibited`: `iifname "dagger0" ip daddr 169.254.169.254`; `iifname "dagger0" ip6 daddr fd00:ec2::254`; `iifname "dagger0" ip daddr 100.64.0.0/10`; `iifname "dagger0" oifname "tailscale0"`; `iifname "dagger0" ip daddr { 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16 } ip daddr != 10.87.0.0/16`. With Docker's iptables off, no `FORWARD` drop exists, so a default-accept chain would leave the VPC open to jobs: the private-range reject keeps a job off the rest of the VPC, and `policy drop` with the explicit accepts keeps every other path closed. If `br_netfilter` is loaded (acceptance step 2 records it), the forward chain also gets `iifname "dagger0" oifname "dagger0" accept`, which keeps job-to-job traffic working in phase 1; N2's final reject and bridge rule supersede it.
    - `chain loopback { type filter hook prerouting priority raw; iifname != "lo" ip daddr 127.0.0.0/8 counter drop }`.
  - `buildpool-firewall.service` (oneshot, `RemainAfterExit=yes`, `ExecStart=/usr/sbin/nft -f /etc/buildpool/buildpool.nft`, `Before=docker.service`) and `docker.service.d/buildpool.conf` with `Requires=` and `After=` on it.
  - `/etc/docker/daemon.json`, `/etc/systemd/resolved.conf.d/buildpool.conf` (`DNSStubListener=no`) with the `/etc/resolv.conf` link, and `/etc/sysctl.d/90-buildpool.conf` (`net.ipv4.ip_forward=1`), as in Decisions.
  - The installs and restarts, then `docker rm -f dagger-engine` if present and `docker run -d --name dagger-engine --privileged --network host --restart unless-stopped -v dagger-engine-cache:/var/lib/dagger registry.dagger.io/engine:v0.21.12@sha256:<digest> --addr tcp://127.0.0.1:1234 --network-name dagger --network-cidr 10.87.0.0/16`. The digest is read once on the test worker and written in the script **[call]**.
- Modify `.github/workflows/ci.yml`: a `shellcheck` job (`shellcheck -x ops/worker/*.sh`, the runner's preinstalled shellcheck, `timeout-minutes`, `persist-credentials: false`).
- Modify `README.md` (`:58`, `:60`): workers are bootstrapped with `ops/worker/bootstrap.sh` and reapplied only when idle and out of the config (a fleet's instances are replaced through the launch template, never reapplied in place); the engine listens only on the worker's loopback; the Tailscale transport serves it with `tailscale serve` restricted to the submitter.
- Modify `DESIGN.md`: a "Job isolation on workers" paragraph under Worker providers: the engine API and the worker's services are never reachable from a job; metadata needs `HttpTokens=required` and hop limit 1 and is also rejected; engine-side fetches (image pulls, `ADD <url>`) run in the host namespace and can reach the worker's loopback, the VPC, the tailnet and a metadata `GET` (Decisions); full deny-all and the allowlist follow (this plan).

**Tests:** no Rust tests. `shellcheck` in CI.
**Merge:** on its W-tier review and CI. The EC2 acceptance below is not a merge condition: its evidence goes on foreman item fm-oj7pc.11 before foreman's phase 1 release, and N0's PR body says it is pending.

**Acceptance on the test worker:**
1. Before applying N0, from a job (`buildpool run --image curlimages/curl@sha256:<digest> -- sh -c '…'`): record whether `<gateway>:1234` (gateway from `ip route`) accepts a connection. This settles the design report's **[guess]**.
2. Take the worker out of the config when idle (Decisions, reapply order), apply N0 over SSM, and reboot. `nft --version` is recorded (1.0.8 or later). `nft list table inet buildpool` shows the table; `ss -ltn` shows the engine only on `127.0.0.1:1234`; `ss -lunp 'sport = :53'` shows dnsmasq and no `systemd-resolved`; the engine's log line naming its iptables backend is recorded; `lsmod | rg br_netfilter` and `sysctl net.bridge.bridge-nf-call-iptables` are recorded.
3. From a job, each of these fails at once with "No route to host" (curl exit 7), and its rule's counter went up:
   - `<gateway>:1234` and `<gateway>:22`;
   - the worker's primary private IP on `:22` and `:1234`;
   - another instance's private IP in the VPC (a peer, or the test worker's own subnet gateway) on `:22`: "No route to host", from the private-range reject;
   - if the worker runs Tailscale, its tailnet IP on `:1234` and one tailnet peer;
   - `curl -sS -m3 -X PUT -H 'X-aws-ec2-metadata-token-ttl-seconds: 60' http://169.254.169.254/latest/api/token`. That records "rejected by nftables", not "lost to the hop limit".
4. From a job, `nslookup index.crates.io` answers and `curl -sS -m10 https://index.crates.io/config.json` succeeds: phase 1 still works.
5. The controller still runs a normal job through the SSM transport.
6. After `systemctl restart docker` and after a second reboot, steps 2 to 4 still hold.
7. A reapply of a copy of the script with a broken nftables line leaves no `dagger-engine` running and the previous table loaded; a reapply of the real script with one harmless added rule (for example, a named counter) brings the engine back, and `nft list table inet buildpool` shows it, which proves the restart reloaded the file.
8. Stop the test worker with its EBS cache intact.

**Note:** this is the fix the phase 1 release waits on. foreman's release precondition 6 (the metadata probe) stays; question Q6 lists what to add there.

### N1: Require a network policy on every job (fm-oj7pc.2)

**Goal:** every submission says what network its job needs, and a client that does not say gets a readable refusal (J's 400) instead of a guess.
**Live caller:** `prepare` (`engine.rs:97-131`) through `submit`, and the CLI's `run` (`main.rs:383`).

**Files:**
- Modify `crates/buildpool/src/job.rs` (57 → ~125): `pub struct Networks { run: Network, build: Network }` and `pub enum Network { None, Allow { hosts: Vec<String> } }` (serde `tag = "kind"`, kebab-case, `deny_unknown_fields`, no defaults), the required `network` field on `Job`, and `Network::validate`, the one host check (see Decisions). Tests in a `#[cfg(test)]` module.
- Modify `crates/buildpool/src/lib.rs` (26 → 26): `pub use job::{…, Network, Networks}`.
- Modify `crates/buildpool/src/engine.rs` (471 → ~485): `prepare` validates both lists, refuses `build: Allow` with an `Image` source, and refuses any `Allow` with "this Buildpool cannot give jobs network yet: it has no egress signing key". E5 makes that refusal depend on the config.
- Modify `crates/buildpool/src/controller/database.rs` (~565 → ~566): the test fixture (`database.rs:548`) gets `network: Networks { run: Network::None, build: Network::None }`.
- Modify `crates/buildpool-cli/src/main.rs` (475 → ~478): `run` sends `None` for both (`main.rs:383-387`). E6 adds the flags.

`dagger.rs` does not change: `DockerContext(PathBuf)` stays, and only `None` is accepted until E5. The README paragraph on the `network` field goes in N2, which is where `None` becomes true.

**Tests:** `a_job_without_network_is_refused` (serde; the error names `network`), `network_none_and_allow_round_trip`, `a_host_with_a_wildcard_port_ip_or_uppercase_is_refused`, `more_than_32_hosts_are_refused`, `hosts_over_2_kib_in_total_are_refused`, `an_allow_job_is_refused_without_egress`, `a_build_allow_with_an_image_source_is_refused`.
**Verify:** CI green; the per-PR set on the test worker. No EC2 run: nothing on the worker changes.

### E1: Add the egress proxy (fm-oj7pc.2)

**Goal:** a small proxy binary that lets a job reach exactly the hosts its token lists, and the one token signer.
**Live caller:** `buildpool-egress serve` and `buildpool-egress token` (`main.rs`).

**Files:**
- Modify `Cargo.toml` (workspace): add `crates/buildpool-egress` to `members`, plus the new workspace dependencies.
- Modify `Cargo.lock`.
- Create `crates/buildpool-egress/Cargo.toml`: features `default = ["proxy"]`, `proxy = [tokio, rustls, httparse, clap]`; `ed25519-dalek` (with `pkcs8`, `pem`), `base64`, `serde`, `serde_json` always. `[[bin]] required-features = ["proxy"]`. `indexing_slicing = "deny"` for this crate (it handles untrusted input).
- Create `crates/buildpool-egress/src/lib.rs` (~150): `Claims`, `sign(&Claims, &SigningKey) -> String` (the one encoder), `verify(token, &VerifyingKey, now) -> Result<Claims>` (signature, expiry), `Claims::allows(host)`, the key fingerprint.
- Create `crates/buildpool-egress/src/proxy.rs` (~290): accept; parse the request head with `httparse`; `GET /attest`; CONNECT `host:443` with `Proxy-Authorization: Basic` decoding to user `buildpool` and a valid token for that host; resolve through an injected `Resolve` trait (`tokio::net::lookup_host` in production); refuse non-global addresses (`is_global`); reply `200`; read the ClientHello through rustls' `Acceptor`; require SNI == host; connect to the vetted address through an injected `Connect` trait (`TcpStream::connect` in production), never resolving again; forward the buffered bytes; then copy both ways. Limits: 8 KiB request head, 10 s to the ClientHello, a connection cap **[call: 256]**.
- Create `crates/buildpool-egress/src/main.rs` (~70): `serve --listen <addr> --public-key <pem>` and `token --key <pem> --host <host>… [--ttl <seconds>]`, which prints a signed token.

**Tests (loopback listeners; a fake resolver that answers a global address such as `1.1.1.1` and a fake connector that maps it to a loopback listener; tokens signed with a test key):** `a_signed_token_verifies_and_round_trips_its_claims`, `a_valid_token_reaches_its_host`, `the_proxy_connects_to_the_vetted_address_without_a_second_lookup`, `a_host_not_in_the_token_is_refused`, `an_expired_token_is_refused`, `a_tampered_token_is_refused`, `a_proxy_authorization_other_than_basic_buildpool_is_refused`, `a_port_other_than_443_is_refused`, `a_host_resolving_to_a_private_or_metadata_address_is_refused`, `an_sni_other_than_the_host_is_refused`, `a_request_other_than_connect_or_attest_is_refused`, `an_oversized_request_head_is_refused`, `a_token_for_32_hosts_of_2_kib_fits_the_request_head`, `attest_returns_the_key_fingerprint`.
**Verify:** CI green; the per-PR set on the test worker. `cargo tree -p buildpool --no-default-features -e normal` is unchanged (the client does not depend on this crate).

### E3: Release the egress proxy as a signed asset (owner's call Q1)

**Goal:** workers install a binary built by GitHub Actions from a tag the owner made, with provenance, so no toolchain runs at boot.
**Live caller:** the owner's tag `egress-v<version>`; E4's bootstrap downloads the asset.

**Files:**
- Create `.github/workflows/release-egress.yml`: on `push` of tags `egress-v*` only; `contents: write`, `id-token: write`, `attestations: write` for that job alone; pinned actions; `cargo build --locked --release -p buildpool-egress --target x86_64-unknown-linux-gnu` on `ubuntu-24.04` (the workers' Ubuntu); `actions/attest-build-provenance`; a release with the binary and its `.sha256`. `zizmor` reports nothing.
- Modify `README.md`: how a release is cut (owner only) and how to check it (`gh attestation verify`).

**Owner steps:** turn on immutable releases for the repository; cut the first tag.

### E4: Run the egress proxy on workers (fm-oj7pc.2)

**Goal:** every worker runs the proxy on the gateway, reachable from jobs only on port 3128, and itself unable to open connections to private or metadata addresses except DNS to its resolver. E4 merges before N2, so that N2's bootstrap is the single switch: on an N0 worker the proxy sits idle while jobs still reach the internet directly.
**Live caller:** the bootstrap.

**Files:**
- Modify `ops/worker/bootstrap.sh` (~120 → ~165): the `buildpool-egress` system user (made by N0's bootstrap); download the release asset at the pinned version and check the SHA-256 written in the script; the public key from a user-data variable (`BUILDPOOL_EGRESS_PUBLIC_KEY`, PEM) written to `/etc/buildpool/egress.pub`; `buildpool-egress.service` (`User=buildpool-egress`, `NoNewPrivileges`, `ProtectSystem=strict`, `PrivateTmp`, `CapabilityBoundingSet=` empty, `After=` the engine, listening on `10.87.0.1:3128`). nftables:
  - input: `iifname "dagger0" ip daddr 10.87.0.1 tcp dport 3128 accept` before the reject.
  - a new `chain output { type filter hook output priority filter - 10; }` for `meta skuid "buildpool-egress"`: `ct state established,related accept` (its replies to jobs on `dagger0`); then `udp`/`tcp` port 53 to the resolvers accept, where the bootstrap writes the `nameserver` addresses of `/run/systemd/resolve/resolv.conf` into the rule when it writes the file (IPv4 nameservers in an `ip` rule, IPv6 ones in an `ip6` rule; an empty set would be an nftables syntax error, so the bootstrap emits each family's rule only when it has addresses and exits with a clear error only when both are empty). A resolver address that changes later fails closed (Decisions). Then `counter reject with icmpx admin-prohibited` for loopback, private, link-local, CGNAT and unique-local ranges.
- Modify `README.md`, `DESIGN.md`: the proxy, its user and its limits.

**Acceptance on the test worker (N0 rules plus E4):** the service is active; from a job, `curl http://10.87.0.1:3128/attest` prints the fingerprint; a CONNECT without a token gets `407`; with a token from `buildpool-egress token --host index.crates.io` (test key pair), `curl --proxy http://buildpool:<token>@10.87.0.1:3128 https://index.crates.io/config.json` succeeds and `https://example.com` through the same token is refused; as the `buildpool-egress` user, `getent hosts index.crates.io` answers and `curl -m3 http://169.254.169.254/` fails with "No route to host".

### N2: Refuse workers that do not isolate jobs (fm-oj7pc.2)

**Goal:** `None` is true: the worker rejects all job traffic except the proxy, jobs cannot reach each other, and the controller runs a job only on a worker that just proved it.
**Live caller:** `connect` (`engine.rs:450-485`) calls the probe for every job.

**Files:**
- Modify `ops/worker/bootstrap.sh` (~165 → ~175):
  - input from `dagger0` keeps only `established,related` and the proxy port (DNS goes);
  - forward replaces N0's final `iifname "dagger0" oifname != "dagger0" accept` (and, if N0 added it for `br_netfilter`, `iifname "dagger0" oifname "dagger0" accept`) with `iifname "dagger0" counter reject with icmpx admin-prohibited`, after N0's rejects;
  - a new `table bridge buildpool` (destroyed and recreated like the inet table) with `chain forward { type filter hook forward priority filter - 10; meta ibrname "dagger0" counter drop }`.
- Modify `crates/buildpool/src/dagger.rs` (357 → ~410): `Session::probe(&self, platform) -> Result<()>`: one `withExec` in the pinned busybox image with a nonce env, running a fixed script that prints one `name=<result>` line per check (`rejected`, `refused`, `timeout`, `reached` or `answered`); `fn judge(output) -> Result<()>` is the pure part.
- Modify `crates/buildpool/src/engine.rs` (~485 → ~491): `connect` calls `session.probe` after `Session::open`; its time counts in `connection_ms`.
- Modify `DESIGN.md`: the deny-all rule, the bridge rule and its residual ARP-to-gateway risk (Decisions), the probe and that Mac workers take no jobs until Colima enforces the same.
- Modify `README.md`: the job's required `network` field (`run` and `build`) and the 400 for a job without it; a worker must run the repository's bootstrap; the probe's refusal reason; Mac workers.

**Tests (pure, on `judge`):** `a_probe_with_every_check_rejected_passes`, `a_probe_that_reached_the_internet_refuses_the_worker`, `a_probe_that_reached_the_engine_api_ssh_or_metadata_refuses_the_worker`, `a_probe_check_refused_or_timed_out_refuses_the_worker`, `a_probe_whose_dns_answered_refuses_the_worker`, `a_probe_with_missing_or_extra_lines_refuses_the_worker`. The busybox error text the script maps to `rejected` is taken from a real run on the test worker **[guess: busybox prints "No route to host" for `EHOSTUNREACH`]**.
**Acceptance on the test worker:** take the worker out of the config when idle and reapply the bootstrap. A `None` job: `curl https://example.com`, `curl https://index.crates.io/config.json`, the metadata `PUT`, `<gateway>:1234` and `<gateway>:22` fail with "No route to host", and `nslookup example.com` gets no answer. Two jobs at once: one listens with `nc -l -p 8080`, the other cannot connect to its address, and the bridge rule's counter went up. A worker with the table deleted (`nft delete table inet buildpool`) is refused with a reason that lists every failing check, `internet` among them (the judge lists all of them, not the first); then reload and stop the worker. Record the probe's time.

### E5: Sign per-job egress tokens in the controller (fm-oj7pc.2)

**Goal:** an `Allow` job gets a token for its run hosts and the proxy address in its environment, and its Docker build gets one for its build hosts.
**Live caller:** `Session::execute` (`dagger.rs:134-257`) for `Allow` jobs.

**Files:**
- Modify `crates/buildpool/Cargo.toml`: `buildpool-egress = { path = "../buildpool-egress", default-features = false, optional = true }` in the `engine` feature.
- Modify `Cargo.lock`.
- Modify `crates/buildpool/src/config.rs` (232 → ~255): `[egress]` with `signing_key` (path, read once at load, file mode 0600 checked) and `proxy` (default `http://10.87.0.1:3128`), as a `pub(crate)` `EgressConfig` that `lib.rs` does not export.
- Modify `crates/buildpool/src/engine.rs` (~491 → ~505): `prepare` accepts `Allow` when `[egress]` is set and refuses any `*_PROXY` env key (any case); the tokens are signed per attempt with `buildpool_egress::sign`.
- Modify `crates/buildpool/src/dagger.rs` (~410 → ~455): the run token as a secret (`secret(uri: "env://…", cacheKey: <sorted hosts>)` from the per-job `dagger session` environment, or `setSecret` if that is not resolved there **[guess, checked on EC2]**) mounted as `HTTPS_PROXY` and `https_proxy`; the build token as `buildArgs` `HTTPS_PROXY`; the probe also checks `/attest` against the configured key's fingerprint.

**Tests:** `an_allow_job_is_accepted_with_egress_configured`, `a_job_setting_a_proxy_variable_is_refused`, `a_signing_key_readable_by_others_is_refused`, `the_probe_refuses_a_worker_with_another_key`, `debug_output_never_shows_a_token` (the token is never in `Debug`, logs or error text).
**Acceptance on the test worker:** with a key pair, an `Allow { hosts: ["index.crates.io"] }` job reaches `https://index.crates.io/config.json` and not `https://example.com`; the metadata address and `<gateway>:1234` still fail; a Docker context with `RUN curl -fsS https://index.crates.io/config.json` builds with that build list and fails without it; **building the same context twice with two different tokens hits the cache the second time** (else question Q4); a non-fresh `Allow` job run twice with the same hosts hits the exec cache.

### E6: Let jobs and the CLI list the hosts they may reach (fm-oj7pc.2)

**Goal:** the CLI and the example config expose the allowlist.
**Live caller:** `buildpool run --allow-host`.

**Files:**
- Modify `crates/buildpool-cli/src/main.rs` (~478 → ~492): `--allow-host HOST` (repeatable) for the run list and `--build-allow-host HOST` for the Docker build list; none means `Network::None`.
- Modify `buildpool.example.toml`: an `[egress]` table.
- Modify `README.md`: the flags, the key setup with `openssl`, `buildpool-egress token` for checks, the probe.
- Modify `DESIGN.md:72`: network isolation is covered, and how.

**Tests:** `allow_host_flags_build_an_allow_list`, `no_flags_mean_no_network`.
**Acceptance on the test worker:** foreman phase 1's acceptance list for U2: `curl https://example.com` fails with `None`, `curl https://index.crates.io` succeeds with `--allow-host index.crates.io`, and the metadata address fails in both. Then `cargo fetch --locked` of a small lockfile with `--allow-host index.crates.io --allow-host static.crates.io` and an empty cargo cache succeeds.

## Rollout

1. **R, phase 1's controller.** R is J's merge commit, which is before N1. foreman's phase 1 release names R, and phase 1's controller stays at R until step 4. Between N1's merge and step 4, `main` is not deployable to phase 1's controller: a controller past N1 refuses every phase 1 submission.
2. **N0 now**, on the test worker. Then every worker and the ASG launch template run N0's bootstrap at N0's merge commit (B0) before foreman's phase 1 release. A worker named in the config moves per the reapply order in Decisions. Fleet: update the launch template, pause the submitters, terminate each instance once idle, and let the ASG relaunch it, until every instance runs B0. It changes nothing for jobs that need the internet.
3. **Workers and launch templates stay at B0 until step 4.** A bootstrap from N2 or later rejects all job traffic, so a phase 1 job on it (from R, which sends no host list) would fail its check for real. E4 merges before N2, so N2's bootstrap is the single deny-all switch.
4. **The switch, at one commit S with N1 to E6, in this order:**
   1. The controller moves from R to S. A foreman pinned before U2 now gets a 400 and runs its checks on the Mac, logged (foreman's phase 1 fallback); the probe refuses B0 workers, so no job runs open.
   2. Every worker moves from B0 to S's bootstrap, and the launch template with it. A worker named in the config is reapplied only when idle and out of the config, in the order in Decisions (the controller is idle at this step, since step 1 just moved it). A fleet's instances are never reapplied in place: update the launch template, pause the submitters, terminate the idle instances and let the ASG relaunch them.
   3. foreman's phase 2 re-pin, which sends `run: Allow` with its `[permissions] network` list and `build: Allow` with its image hosts, is released. Its re-pin PR merges against S beforehand.
5. Stop the test worker after each EC2 check, with its EBS cache intact.

## EC2 access (owner's call Q2)

Every EC2 check uses the test worker that `AGENTS.local.md` names. N0, E4, N2, E5 and E6 need SSM `SendCommand` and `StartSession` on that instance, and EC2 `DescribeInstances`, `StartInstances` and `StopInstances` on it. A clean launch from the bootstrap (recommended once, before more workers) also needs `RunInstances`, `TerminateInstances` and `iam:PassRole` for the worker role. The Mac needs AWS CLI v2, the Session Manager plugin and the v0.21.12 `dagger` CLI. None of this blocks merging; it blocks acceptance, and N0's acceptance blocks foreman's phase 1 release.

## Open questions

- **Q1 (owner).** Ship `buildpool-egress` as a release asset from an owner-made tag, with provenance and immutable releases (recommended), or build it at boot from the tag?
- **Q2 (owner).** Which AWS operator access may the EC2 checks use (above)? Recommended: a profile scoped to the test worker's instance and its role, plus `RunInstances` for one clean launch.
- **Q3.** Mac workers take no jobs after the switch. Accept until Colima enforces the same (recommended, fail closed), or keep Mac workers for jobs that declare `None` without enforcement (not recommended: `None` would be false there)?
- **Q4.** If E5 shows that the build token changes the Docker build cache key, every job rebuilds its image. Fallback: images built by CI and pulled by digest, with no build network in Buildpool. That changes foreman's phase 1 Docker-context-only decision, so it goes back to the foreman lane.
- **Q5.** Port 443 only: `apt` over `http://` does not pass. The Ubuntu archive answers over HTTPS (`https://archive.ubuntu.com/…/Release` gave 200 on 2026-12-06), but `ubuntu:24.04` may lack `ca-certificates` **[guess]**, so foreman's Dockerfile would need a base image that has them. Recommended: keep the proxy CONNECT-only and fix it in the Dockerfile before the re-pin; the alternative is plain-HTTP forwarding for allowed hosts, which adds a second request path to the proxy.
- **Q6 (foreman lane, next PR touching foreman's phase 1 plan).**
  - Release preconditions: every worker and the ASG launch template run N0's bootstrap (B0, named by commit); phase 1's controller runs R.
  - Precondition 6 adds, from a job: `<gateway>:1234` and the worker's IP on `:22` fail, and the metadata `PUT` fails with the nftables counter up; and from the controller: the engine address and the metadata address refuse a connection. Evidence recorded on fm-oj7pc.11.
  - The U2 section: J (as R) and N0 (fm-oj7pc.11) gate phase 1's release; N1 to E6 gate phase 2; R stays before N1 through phase 1.
  - `docs/testing.md` (PR F): jobs have internet only; metadata, the engine API, the worker and the tailnet are closed by N0.
  - Phase 2 notes: the re-pin sends both the run and the build list; Q4's prebuilt fallback; Q5's HTTPS apt and CA bundle before the re-pin.
- **Q7.** Tailscale transport: anyone the tailnet rules allow to reach the engine port is root on the worker. Recommended: keep it documented as `tailscale serve` restricted to the submitter's node (N0's README), and add no code.

## Not verified

- That a job can reach `10.87.0.1:1234` today (N0 acceptance step 1 settles it).
- That the engine runs in the host namespace at all, with its CNI bridge, masquerading and forwarding working after reboots. If not, N0 is re-planned.
- DNS in the host namespace: that turning off resolved's stub frees `:53` for dnsmasq, and that the host and jobs still resolve (N0 acceptance steps 2 and 4).
- The iptables backend: that with Docker's iptables off, the backend the engine picks keeps jobs on the internet across reboots, and that `ip_forward` stays on (N0 acceptance step 6).
- That `PUT /v1/config` goes through once the submitters are paused and the jobs have ended, and that the config can drop and re-add a worker without losing its cache volume (the reapply order in Decisions). The 409 rule itself is in the code (`database.rs:273-275`).
- That busybox reports a rejected connection as "No route to host" (N2's judge).
- `secret(uri: "env://…")` resolution from the per-job `dagger session` (E5 acceptance).
- Whether Dagger's call cache keys on the proxy build argument, as against BuildKit's own cache (E5 acceptance, else Q4).
- The probe's time per job.
- Whether `ubuntu:24.04` has `ca-certificates` (Q5).
