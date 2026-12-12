from contextlib import closing
import importlib.util
import json
import subprocess
import sys
from pathlib import Path
import sqlite3
import tempfile
import unittest
from unittest.mock import patch

import install
import services

spec = importlib.util.spec_from_file_location("tart", Path(__file__).resolve().parents[2] /
                                             "crates/buildpool/src/engine/tart.py")
tart = importlib.util.module_from_spec(spec)
spec.loader.exec_module(tart)


class Studio(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)
        self.database = self.root / "controller.sqlite"
        self.backups = self.root / "backups"

    def database_fixture(self):
        db = sqlite3.connect(self.database)
        self.addCleanup(db.close)
        db.executescript("""
            pragma journal_mode=wal;
            create table config(version integer, toml text);
            insert into config values(1,'workers=[]');
            create table jobs(finished_ms integer);
            insert into jobs values(42);
            create table leases(id integer);
        """)
        return db

    def test_online_snapshot_and_retention(self):
        live = self.database_fixture()
        for count in range(9):
            with patch.object(services.time, "strftime", return_value=f"20261201-00000{count}"):
                latest = services.backup(self.database, self.backups)
        self.assertEqual(len(list(self.backups.glob("controller-*.sqlite"))), 7)
        self.assertEqual(latest.stat().st_mode & 0o777, 0o600)
        self.assertEqual(install.verify(latest), "workers=[]")
        self.assertEqual(install.verify(self.backups / "last-drained.sqlite"), "workers=[]")
        live.execute("delete from jobs")
        with closing(sqlite3.connect(latest)) as copy:
            self.assertEqual(copy.execute("select * from jobs").fetchall(), [(42,)])

    def test_failed_backup_preserves_previous(self):
        self.database_fixture()
        good = services.backup(self.database, self.backups)
        with self.assertRaises(sqlite3.Error):
            services.backup(self.root / "missing", self.backups)
        self.assertEqual(install.verify(good), "workers=[]")

    def test_reject_live_leases(self):
        live = self.database_fixture()
        live.execute("insert into leases values(1)")
        live.commit()
        with self.assertRaisesRegex(ValueError, "leases"):
            install.verify(services.backup(self.database, self.backups))

    def test_source_and_cache_boundaries(self):
        source = self.root / "source"
        source.mkdir()
        (source / ".env").write_text("private")
        (source / "main").write_text("hello")
        stage = self.root / "input"
        stage.mkdir()
        job = dict(source=str(source), caches={"target": "/workspace/target"},
                   argv=["true"], env={}, output=None)
        tree = tart.snapshot(job, stage, [".env"])
        self.assertFalse((tree / ".env").exists())
        request = dict(job=job, slot=1, scoped=["target"])
        with patch.object(tart, "HOME", self.root):
            def cache():
                return tart.mounts("buildpool-golden-gate", request, tree)
            first = cache()
            self.assertEqual(first, cache())
            (tree / "main").write_text("changed")
            self.assertNotEqual(first, cache())
            (tree / "main").write_text("hello")
            job["source"] += "-other"
            self.assertNotEqual(first, cache())

    def test_export_never_follows_guest_link_or_overwrites(self):
        secret = self.root / "secret"
        secret.write_text("x")
        link = self.root / "link"
        link.symlink_to(secret)
        destination = self.root / "out"
        with self.assertRaises(OSError):
            tart.export(link, destination)
        self.assertFalse(destination.exists())
        tart.export(secret, destination)
        with self.assertRaises(FileExistsError):
            tart.export(secret, destination)

    def test_guest_argv_env_and_nonzero_exit(self):
        share = self.root / "share"
        source = share / "input"
        (source / "tree").mkdir(parents=True)
        (share / "result").mkdir()
        value = "literal $HOME & * ' space"
        req = dict(argv=[sys.executable, "-c",
                         "import sys, os;print(sys.argv[1]);print(os.environ['ARG']);sys.exit(17)", value],
                   env={"ARG": value}, mounts=[], output=None)
        (source / "command.json").write_text(json.dumps(req))
        code = tart.GUEST.replace("/Volumes/My Shared Files", str(share))
        output = subprocess.check_output([sys.executable, "-I", "-c", code],
                                         env={"HOME": str(self.root)}, text=True)
        self.assertEqual(output.splitlines(), [value, value])
        self.assertEqual((share / "result/exit").read_text(), "17")

    def test_health_rejects_stale_snapshot(self):
        with patch.object(services, "BACKUPS", self.backups):
            with self.assertRaises(RuntimeError):
                services.recent()
            self.database_fixture()
            services.backup(self.database, self.backups)
            services.recent()
            with patch.object(services.time, "time", return_value=10**12):
                with self.assertRaises(RuntimeError):
                    services.recent()
