"""Install and run the Studio's local console, online snapshots and checks."""
import getpass
import json
import os
from pathlib import Path
import plistlib
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
import urllib.request
from contextlib import closing

HOME = Path.home()
BASE = HOME / "Library/Application Support/Buildpool"
ROOT = BASE / "operations"
DB = BASE / "state/controller.sqlite"
BACKUPS = HOME / "Library/Application Support/Buildpool Backups"
LOG = HOME / "Library/Logs/Buildpool"
AGENTS = HOME / "Library/LaunchAgents"
PORT = 7380


def backup(database=DB, directory=BACKUPS, keep=7):
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    stamp = time.strftime("%Y%m%d-%H%M%S", time.gmtime())
    destination = directory / f"controller-{stamp}.sqlite"
    with tempfile.TemporaryDirectory(dir=directory) as work:
        path = Path(work) / "snapshot.sqlite"
        with closing(sqlite3.connect(database.as_uri() + "?mode=ro", uri=True)) as source, \
                closing(sqlite3.connect(path)) as copy:
            source.backup(copy, pages=512)
            copy.execute("PRAGMA journal_mode=DELETE")
            if copy.execute("PRAGMA integrity_check").fetchall() != [("ok",)]:
                raise RuntimeError("snapshot integrity check failed")
            copy.execute("SELECT version FROM config").fetchone()
            jobs = copy.execute("SELECT count(*) FROM jobs").fetchone()[0]
            drained = not copy.execute(
                "SELECT EXISTS(SELECT 1 FROM jobs WHERE finished_ms IS NULL) OR EXISTS(SELECT 1 FROM leases)"
            ).fetchone()[0]
        path.chmod(0o600)
        path.replace(destination)
        if drained:
            clean = Path(work) / "clean"
            os.link(destination, clean)
            clean.replace(directory / "last-drained.sqlite")
    for old in sorted(directory.glob("controller-????????-??????.sqlite"), reverse=True)[keep:]:
        old.unlink()
    print(destination, jobs, "jobs")
    return destination


# These probes belong to this installation, not to remote console entries.
WORKER_CHECKS = {
    ("studio", "linux/arm64"): "linux_engine",
    ("studio-macos", "darwin/arm64"): "macos_base",
}


def add_worker_checks(snapshot):
    try:
        report = json.loads((ROOT / "health.json").read_text())
    except (OSError, ValueError):
        return
    if not isinstance(report, dict) or type(report.get("observed_at")) is not int:
        return
    checks = report.get("checks")
    if not isinstance(checks, dict):
        return
    for worker in snapshot["workers"]:
        if not isinstance(worker, dict) or worker.get("provider") != "mac" or worker.get("state") != "unknown":
            continue
        key = WORKER_CHECKS.get((worker.get("id"), worker.get("platform")))
        if key and type(checks.get(key)) is bool:
            worker["local_check"] = dict(kind=key, passed=checks[key], observed_ms=report["observed_at"] * 1000)


def console():
    # services.py and the console gateway are installed side by side.
    import serve

    def read(controller, resource, start, end):
        value = serve.fetch(controller, resource, start, end)
        if resource == "snapshot" and controller.origin == "http://127.0.0.1:7347":
            add_worker_checks(value)
        return value

    token = subprocess.check_output([
        "/usr/bin/security", "find-generic-password", "-s", "dev.buildpool.observer-token",
        "-a", getpass.getuser(), "-w", str(HOME / "Library/Keychains/login.keychain-db")
    ], text=True).strip()
    os.environ["BUILDPOOL_STUDIO_OBSERVER"] = token
    return serve.main(["--config", str(ROOT / "control.toml")], reader=read)


def live():
    end = int(time.time() * 1000)
    url = f"http://127.0.0.1:{PORT}/api/state?from_ms={end-3600000}&to_ms={end}"
    for _ in range(6):
        with urllib.request.urlopen(url, timeout=6) as response:
            view = json.load(response)["controllers"][0]
        if view["status"] == "live":
            return
        time.sleep(1)
    raise RuntimeError("controller snapshot unavailable")


def engine():
    ssh = "/Volumes/Containers/colima/_lima/colima-buildpool/ssh.config"
    subprocess.run(["/usr/bin/ssh", "-o", "BatchMode=yes", "-F", ssh, "lima-colima-buildpool",
                    "systemctl is-active --quiet buildpool-firewall && "
                    "systemctl is-active --quiet buildpool-egress && "
                    "ss -lnt | grep -q '10.87.0.1:3128'"], check=True, timeout=10)
    subprocess.run([str(BASE / "bin/dagger"), "query"], input=b"{version}\n",
                   cwd=ROOT, check=True, timeout=25, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                   env=dict(os.environ, _EXPERIMENTAL_DAGGER_RUNNER_HOST="unix://" + str(HOME / ".local/state/buildpool/engine.sock"),
                            DAGGER_NO_NAG="1"))


def recent():
    if not any(p.stat().st_mtime > time.time() - 93600 for p in BACKUPS.glob("controller-*.sqlite")):
        raise RuntimeError("no snapshot in 26 hours")


def health():
    errors = {}
    checks = {"controller_and_console": live, "linux_engine": engine, "backup": recent}
    if (ROOT / "macos-enabled").exists():
        checks["macos_base"] = lambda: subprocess.run(
            ["/opt/homebrew/bin/tart", "get", "buildpool-golden-gate"], check=True, timeout=15,
            env=dict(os.environ, TART_HOME="/Volumes/Containers/buildpool-tart"),
            stdout=subprocess.DEVNULL)
    for name, check in checks.items():
        try:
            check()
        except Exception as exc:
            errors[name] = str(exc)
    status = ROOT / "health.json"
    previous = json.loads(status.read_text())["errors"] if status.exists() else {}
    results = {name: name not in errors for name in checks}
    report = json.dumps(dict(observed_at=int(time.time()), checks=results, errors=errors))
    tmp = status.with_suffix(".tmp")
    tmp.write_text(report)
    tmp.replace(status)
    if set(previous) != set(errors):
        message = "Check " + ", ".join(errors) if errors else "All checks recovered"
        subprocess.run(["/usr/bin/osascript", "-e", f'display notification "{message}" with title "Buildpool"'])
    if errors or previous:
        print(report)
    return int(bool(errors))


def agent(task, arguments, interval=None, environ=None):
    label = "dev.buildpool." + task
    plist = AGENTS / (label + ".plist")
    spec = dict(Label=label, ProgramArguments=arguments, RunAtLoad=True,
                StandardErrorPath=str(LOG / (task + ".err.log")),
                StandardOutPath=str(LOG / (task + ".out.log")))
    if interval:
        spec["StartInterval"] = interval
    else:
        spec.update(KeepAlive=True, ThrottleInterval=15)
    if environ:
        spec["EnvironmentVariables"] = environ
    domain = f"gui/{os.getuid()}"
    if plist.exists():
        old = plistlib.loads(plist.read_bytes())
        if old["ProgramArguments"][:2] != arguments[:2]:
            raise RuntimeError(f"another installation owns {label}")
        subprocess.run(["launchctl", "bootout", domain + "/" + label], capture_output=True)
    plist.write_bytes(plistlib.dumps(spec))
    subprocess.run(["launchctl", "bootstrap", domain, str(plist)], check=True)


def install():
    ui = Path(__file__).resolve().parents[2] / "control-ui"
    for path in [ROOT, AGENTS, LOG]:
        path.mkdir(mode=0o700, exist_ok=True, parents=True)
    shutil.copy2(__file__, ROOT / "services.py")
    shutil.copy2(ui / "serve.py", ROOT)
    shutil.copytree(ui / "static", ROOT / "static", dirs_exist_ok=True)
    (ROOT / "control.toml").write_text(f'''listen_port = {PORT}
[[controllers]]
label = "Studio"
url = "http://127.0.0.1:7347"
token_env = "BUILDPOOL_STUDIO_OBSERVER"
''')
    for task, interval in [("console", None), ("backup", 86400), ("health", 300)]:
        agent(task, [sys.executable, str(ROOT / "services.py"), task], interval)
        if task == "backup":
            for _ in range(30):
                if any(BACKUPS.glob("controller-*.sqlite")):
                    break
                time.sleep(1)


if __name__ == "__main__":
    os.umask(0o077)
    action = {"install": install, "console": console, "backup": backup, "health": health}[sys.argv[1]]
    result = action()
    sys.exit(result if isinstance(result, int) else 0)
