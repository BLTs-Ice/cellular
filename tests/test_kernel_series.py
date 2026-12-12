"""Exercise snapshot checks and prove that replay leaves the caller's tree alone."""
from hashlib import sha256
import json
from pathlib import Path
import runpy
import subprocess
from tempfile import TemporaryDirectory
import unittest

CHECK = runpy.run_path(str(Path(__file__).resolve().parents[1] / "tools/check-kernel"))


class SeriesTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.patches = self.root / "patches"
        self.patches.mkdir()
        self.patch = self.patches / "0001-example.patch"
        self.source = self.root / "source"
        self.source.mkdir()
        self.git("init", "-q", "--object-format=sha1")
        self.git("config", "user.name", "Example Author")
        self.git("config", "user.email", "example@example.org")
        sample = self.source / "example"
        sample.write_text("first\n")
        self.git("add", "example")
        self.git("commit", "-q", "-m", "Initial file")
        base = self.git("rev-parse", "HEAD")
        sample.write_text("second\n")
        self.git("commit", "-qas", "-m", "Change the sample\n\nAssisted-by: LLM")
        revision = self.git("rev-parse", "HEAD")
        self.patch.write_bytes(self.call("format-patch", "-1", "--stdout", "--no-signature"))
        self.series = dict(base=base, revision=revision, tree=self.git("rev-parse", "HEAD^{tree}"),
                           patches=[dict(file=self.patch.name, commit=revision,
                                         sha256=sha256(self.patch.read_bytes()).hexdigest())])
        (self.root / "series.json").write_text(json.dumps(self.series))

    def call(self, *args):
        return subprocess.check_output(
            ["git", "-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null", *args],
            cwd=self.source, timeout=10)

    def git(self, *args):
        return self.call(*args).decode().strip()

    def test_replay_isolated_from_staged_and_unstaged_work(self):
        sample = self.source / "example"
        sample.write_text("pending\n")
        self.git("add", "example")
        sample.write_text("more edits\n")
        staged = self.git("write-tree")
        series, paths = CHECK["verify_series"](self.root)
        CHECK["replay"](self.source, series, paths)
        self.assertEqual(self.git("write-tree"), staged)
        self.assertEqual(sample.read_text(), "more edits\n")
        self.assertEqual(self.git("rev-parse", "HEAD"), series["revision"])

    def test_reject_unexpected_tree(self):
        series, paths = CHECK["verify_series"](self.root)
        series["tree"] = "0" * 40
        with self.assertRaisesRegex(SystemExit, "tree mismatch"):
            CHECK["replay"](self.source, series, paths)

    def test_reject_modified_or_missing_patch(self):
        self.patch.write_bytes(self.patch.read_bytes() + b"\n")
        with self.assertRaisesRegex(SystemExit, "Checksum mismatch"):
            CHECK["verify_series"](self.root)
        self.patch.unlink()
        with self.assertRaisesRegex(SystemExit, "disagree"):
            CHECK["verify_series"](self.root)
