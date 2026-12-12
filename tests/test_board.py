"""Check board and WWAN identity using only a temporary sysfs tree."""
import json
import os
from pathlib import Path
import stat
import sys
from tempfile import TemporaryDirectory
from types import SimpleNamespace
import unittest
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "providers/xmm7480"))
import board


class EndpointTests(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(TemporaryDirectory()))
        self.pci = self.root / "pci"
        self.wwan = self.root / "wwan"
        self.iosm = self.root / "module/iosm"
        for directory in (self.pci / "driver", self.wwan, self.iosm):
            directory.mkdir(parents=True)
        (self.pci / "driver/module").symlink_to(self.iosm)
        (self.pci / "vendor").write_text("0x8086\n")
        (self.pci / "device").write_text("0x7480\n")
        self.compatible = self.root / "compatible"
        self.compatible.write_bytes(b"apple,d211\0apple,t8015\0")
        for name, value in {"PCI": self.pci, "WWAN": self.wwan, "IOSM": self.iosm}.items():
            self.enterContext(patch.object(board, name, value))
        self.node = self.pci / "wwan/wwan0" / board.RPC.name
        self.node.mkdir(parents=True)
        self.port = self.wwan / board.RPC.name
        self.port.symlink_to(self.node)
        (self.node / "dev").write_text("246:1\n")
        self.device = SimpleNamespace(st_mode=stat.S_IFCHR | 0o600, st_rdev=os.makedev(246, 1))

    def test_matched_pci_node_and_loaded_driver(self):
        self.assertTrue(board.driver_bound())
        self.assertEqual(board.port_number(board.RPC), self.device.st_rdev)
        self.assertIsNone(board.port_number(board.ROM))
        self.assertIsNone(board.port_number(self.root / board.RPC.name))

    def test_wrong_parent_even_with_identical_number(self):
        self.port.unlink()
        other = self.root / "other" / board.RPC.name
        other.mkdir(parents=True)
        (other / "dev").write_text("246:1\n")
        self.port.symlink_to(other)
        self.assertIsNone(board.port_number(board.RPC))

    def test_invalid_sysfs_number_or_missing_driver(self):
        for number in ("", "1", "246:1:2", "246:invalid", "2:" + "9" * 80):
            (self.node / "dev").write_text(number)
            self.assertIsNone(board.port_number(board.RPC))
        (self.node / "dev").write_text("246:1")
        (self.pci / "driver/module").unlink()
        self.assertFalse(board.driver_bound())
        self.assertIsNone(board.port_number(board.RPC))

    def test_refuse_a_regular_file_or_another_modem(self):
        self.device.st_mode = stat.S_IFREG
        self.assertFalse(board.matches(self.device, self.device.st_rdev))
        real_lstat = Path.lstat
        self.device.st_mode = stat.S_IFCHR
        self.device.st_rdev = os.makedev(246, 9)
        with patch.object(board, "detect", return_value={"provider": "xmm7480"}), \
             patch.object(Path, "lstat", lambda path: self.device if path == board.RPC else real_lstat(path)), \
             patch.object(board.os, "open") as opened:
            with self.assertRaises(OSError):
                board.open_port(board.RPC)
            opened.assert_not_called()

    def test_no_device_access_on_unsupported_board(self):
        with patch.object(board, "detect", return_value=None), patch.object(board.os, "open") as opened:
            with self.assertRaises(OSError):
                board.open_port(board.RPC)
            opened.assert_not_called()

    def test_descriptor_replaced_before_open_is_closed_without_io(self):
        with patch.object(board, "detect", return_value={}), \
             patch.object(board, "port_present", return_value=True), \
             patch.object(board.os, "open", return_value=97), \
             patch.object(board.os, "fstat", return_value=self.device), \
             patch.object(board.os, "close") as close:
            self.device.st_rdev = os.makedev(246, 3)
            with self.assertRaises(OSError):
                board.open_port(board.RPC)
            close.assert_called_once_with(97)

    def test_boot_is_blocking_but_rpc_is_nonblocking(self):
        with patch.object(board, "detect", return_value={}), \
             patch.object(board, "port_present", return_value=True), \
             patch.object(board, "port_number", return_value=self.device.st_rdev), \
             patch.object(board.os, "open", return_value=97) as opened, \
             patch.object(board.os, "fstat", return_value=self.device):
            for node in (board.ROM, board.RPC):
                self.assertEqual(board.open_port(node), 97)
                flags = opened.call_args.args[1]
                self.assertTrue(flags & os.O_NOFOLLOW)
                self.assertEqual(bool(flags & os.O_NONBLOCK), node == board.RPC)

    def test_invalid_capability_or_bundle_configuration(self):
        devices = self.root / "devices"
        path = devices / "d211/modem.json"
        path.parent.mkdir(parents=True)
        profile = board.detect(self.compatible, self.pci)
        path.write_text(json.dumps(profile))
        self.assertEqual(board.detect(self.compatible, self.pci, devices), profile)
        for bad in ({"networks": ["4g", "2g"]}, {"ims": "true"}, {"voice_pcm": False},
                    {"pri": "../wrong"}, {"compatible": "apple,d201"}, {"provider": "other"}):
            path.write_text(json.dumps({**profile, **bad}))
            self.assertIsNone(board.detect(self.compatible, self.pci, devices))
