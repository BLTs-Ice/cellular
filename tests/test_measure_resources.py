"""Offline process and cgroup fixtures for the resource sampler."""
import json
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest


METER = Path(__file__).resolve().parents[1] / "tools/measure-resources"


class ResourceTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.base = Path(tmp.name)
        self.proc = self.base / "proc"
        self.sys = self.base / "sys"
        self.cgroups = self.sys / "fs/cgroup/system.slice"
        self.m = runpy.run_path(str(METER))
        self.m["sample"].__globals__.update(
            SYS=self.sys, PROC=self.proc, SUPPLY=self.sys / "class/power_supply",
            CGROUP=self.cgroups, PAGE=16, CLOCK=100)
        self.write(self.proc / "meminfo", "MemTotal: 2048 kB\nMemAvailable: 512 kB\nSUnreclaim: 9 kB")
        self.write(self.proc / "stat", "cpu 30 0 5 45 10 5 4 1 20 2\n")
        self.write(self.sys / "devices/system/cpu/online", "0-5")

    def write(self, path, value):
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(value)

    def task(self, pid, name, start=1, pss=None):
        folder = self.proc / str(pid)
        text = ["S"] + ["0"] * 21
        text[11], text[12] = "10", "5"
        text[19], text[21] = str(start), "3"
        self.write(folder / "comm", name)
        self.write(folder / "stat", f"{pid} (task name ) with spaces) " + " ".join(text))
        if pss is not None:
            self.write(folder / "smaps_rollup", f"Rss: 96 kB\nPss: {pss} kB\n")

    def test_absent_service_and_first_sample(self):
        snap = self.m["sample"]({})
        self.assertEqual((snap["total"], snap["busy"]), (100, 45))
        row = self.m["interval_row"](snap, None, snap["time"])
        self.assertEqual(row["ram"], 1536)
        self.assertIsNone(row["power"]["current_now"])
        self.assertNotIn("cpu", row)
        self.assertEqual(row["cellular"], {"n": 0, "rss": None, "pss": None})

    def test_no_process_metadata_in_report(self):
        self.task(987654, "labwc", pss=55)
        snap = self.m["sample"]({})
        snap["extra"] = "private-test"
        snap["labwc"]["extra"] = "private-test"
        self.assertEqual(snap["labwc"]["us"], 150000)
        row = self.m["interval_row"](snap, None, snap["time"])
        self.assertEqual(row["labwc"], {"n": 1, "rss": 96, "pss": 55})
        self.assertNotIn("private-test", json.dumps(row))
        self.assertNotIn("unit", row["labwc"])

    def test_cgroup_includes_workers_and_hidden_pss_is_unknown(self):
        folder = self.cgroups / "d211-cellular.service"
        self.write(folder / "cpu.stat", "usage_usec 50123\nuser_usec 12")
        self.write(folder / "cgroup.procs", "76\n")
        self.write(folder / "child/cgroup.procs", "77\n")
        self.task(76, "python", pss=25)
        self.task(77, "worker")
        state = self.m["collect"]("cellular", {})
        self.assertEqual(state["n"], 2)
        self.assertEqual(state["rss"], 144)
        self.assertIsNone(state["pss"])
        self.assertEqual(state["us"], 50123)

    def test_service_cpu_does_not_span_a_reset_or_restart(self):
        cpu = self.m["cpu_percent"]
        start = {"n": 1, "us": 300000, "unit": 7}
        end = dict(start, us=330000)
        self.assertEqual(cpu(start, end, 3), 1)
        self.assertIsNone(cpu(start, dict(end, unit=9), 3))
        self.assertIsNone(cpu(start, dict(end, us=0), 3))
        self.assertIsNone(cpu(start, dict(end, us=None), 3))
        self.assertIsNone(cpu(start, dict(end, n=0), 3))

    def test_same_pid_new_task(self):
        cache = {}
        self.task(751, "quickshell", start=100)
        start = self.m["collect"]("quickshell", cache)
        self.task(751, "quickshell", start=900)
        end = self.m["collect"]("quickshell", cache)
        self.assertIsNone(self.m["cpu_percent"](start, end, 2))

    def test_invalid_transfer_is_rejected_before_any_output(self):
        for seconds, interval in (("1", "0"), ("301", "1"), ("5", "2")):
            r = subprocess.run([sys.executable, "-IBS", str(METER), "usb", seconds, interval],
                               stdout=subprocess.PIPE, stderr=subprocess.PIPE, timeout=5)
            self.assertEqual(r.returncode, 2)
            self.assertEqual(r.stdout, b"")

    def test_usb_sends_a_bounded_control_buffer(self):
        result = subprocess.run([sys.executable, "-IBS", str(METER), "usb", "1", "1"],
                                capture_output=True, timeout=7)
        self.assertEqual(result.returncode, 0, result.stderr.decode(errors="replace"))
        self.assertEqual(result.stdout, bytes(1024 * 1024))
        rows = [json.loads(line) for line in result.stderr.splitlines()]
        self.assertEqual(len(rows), 2)
        self.assertIn("cpu", rows[-1])
