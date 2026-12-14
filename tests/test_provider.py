"""Exercise the WWAN protocol with an in-memory modem and entirely synthetic data."""
from pathlib import Path
import struct
import sys
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1] / "providers" / "xmm7480"
sys.path[:0] = [str(ROOT), str(ROOT / "boot")]
import board
import firmware
import ari
import cellulard


class Radio:
    def __init__(self, *replies):
        self.rx = bytearray(b"".join(replies))
        self.tx = []

    def read(self, count):
        if count > len(self.rx):
            raise EOFError
        data = bytes(self.rx[:count])
        del self.rx[:count]
        return data

    def write(self, data):
        self.tx.append(data)


def packet(kind, payload=b""):
    return struct.pack("<II", kind, len(payload)) + payload


def request(name, offset=0, length=64):
    text = name.encode() + b"\0"
    return packet(3, struct.pack("<III", offset, length, len(text)) + text)


class FirmwareTests(unittest.TestCase):
    def setUp(self):
        self.images = {"psi_ram.bin": b"boot", "ebl.bin": b"loader", "bbticket.der": b"ticket",
                       "SYS_SW.elf": b"abcdefgh", "AudioFW.elf": b"123456789"}
        self.replies = [struct.pack("<H", 0x01CE), bytes(76), struct.pack("<HHI", 0, 0, 1),
                        bytes(96), struct.pack("<HHH", 0xAA00, 0xCCCC, 0xA500), packet(1)]
        self.done = packet(4, struct.pack("<I", 0x100))

    def test_normal_transfer_and_padding(self):
        pipe = Radio(*self.replies, request("SYS_SW.elf"), request("AudioFW.elf", 2, 4), self.done)
        firmware.send(pipe, self.images)
        self.assertFalse(pipe.rx)
        self.assertEqual(pipe.tx[0], b"boot")
        self.assertEqual(pipe.tx[2], b"\x06\x00ticket")
        self.assertEqual(pipe.tx[-3:], [b"abcdefgh" + b"\xff" * 56, b"3456", packet(5)])

    def test_whole_system_image_request_uses_bounded_writes(self):
        # D211 requests the complete main image in one read, about 30 MiB.
        # Keep the fixture tiny and count the padded blocks instead.
        nbytes = 30 * firmware.MIB + 11
        pipe = Radio(*self.replies, request("SYS_SW.elf", length=nbytes), self.done)
        lengths = []
        write = pipe.write

        def record(data):
            if len(data) >= 512 * 1024 or lengths and data != packet(5):
                if not lengths:
                    self.assertEqual(bytes(data[:9]), b"abcdefgh\xff")
                self.assertEqual(data[-1], 255)
                lengths.append(len(data))
            else:
                write(data)

        pipe.write = record
        firmware.send(pipe, self.images)
        self.assertEqual(lengths, [512 * 1024] * 60 + [11])
        self.assertEqual(pipe.tx[-1], packet(5))

    def test_request_window_and_image_limits(self):
        for bad in (request("SYS_SW.elf", length=32 * firmware.MIB + 1),
                    request("AudioFW.elf", length=8 * firmware.MIB + 1),
                    request("static.nvm", length=8 * firmware.MIB + 1),
                    request("SYS_SW.elf", offset=64 * firmware.MIB - 1, length=2),
                    request("SYS_SW.elf", length=0)):
            with self.subTest(request=bad), self.assertRaises(ValueError):
                firmware.read_request(bad[8:], (0, 1, 2))

    def test_read_spanning_last_chunk_only_pads_missing_data(self):
        chunk = 512 * 1024
        self.images["SYS_SW.elf"] = b"a" * chunk + b"end"
        pipe = Radio(*self.replies, request("SYS_SW.elf", length=chunk + 6),
                     request("SYS_SW.elf", offset=chunk, length=4), self.done)
        firmware.send(pipe, self.images)
        self.assertEqual(pipe.tx[-4:], [b"a" * chunk, b"end\xff\xff\xff", b"end\xff", packet(5)])

    def test_never_serves_ticket_or_filesystem(self):
        for value in ("../settings.json", "/etc/passwd", "bbticket.der", "test.elf", "ebl.bin"):
            with self.subTest(name=value), self.assertRaises(ValueError):
                firmware.send(Radio(*self.replies, request(value), self.done), self.images)

    def test_unexpected_length_and_sequence(self):
        for part in (struct.pack("<II", 3, 4097), packet(1), packet(4), request("SYS_SW.elf", 5),
                     request("SYS_SW.elf", length=2**31), packet(3, bytes(12))):
            with self.subTest(part=part), self.assertRaises(ValueError):
                firmware.send(Radio(*self.replies, part), self.images)

    def test_incomplete_boot_and_rejected_firmware(self):
        with self.assertRaises(EOFError):
            firmware.send(Radio(*self.replies), self.images)
        with self.assertRaises(ValueError):
            firmware.send(Radio(*self.replies, request("AudioFW.elf"), packet(4, bytes(4))),
                          self.images)

    def test_short_writes_abort(self):
        with patch.object(firmware.os, "write", return_value=1), self.assertRaises(OSError):
            firmware.Channel(77).write(b"test")

    def test_split_reads_and_deadline(self):
        with patch.object(firmware.select, "select", return_value=([77], [], [])), \
                patch.object(firmware.os, "read", side_effect=[b"ab", b"cde"]):
            pipe = firmware.Channel(77)
            self.assertEqual(pipe.read(3), b"abc")
            self.assertEqual(pipe.read(2), b"de")
            pipe.deadline = -1
            with self.assertRaises(TimeoutError):
                pipe.read(1)

    def test_invalid_frame_not_decoded(self):
        message = ari.pack(5, 6, [(1, b"abcd")])
        for end in range(len(message)):
            self.assertIsNone(ari.unpack(message[:end]))
        corrupt = bytearray(message)
        corrupt[15] = 1
        self.assertIsNone(ari.unpack(corrupt))


class BoardTests(unittest.TestCase):
    def setUp(self):
        self.path = Path(self.enterContext(TemporaryDirectory()))
        self.compatible = self.path / "compatible"
        (self.path / "vendor").write_text("0x8086\n")
        (self.path / "device").write_text("0x7480\n")

    def detect(self, name):
        self.compatible.write_bytes(name.encode() + b"\0apple,t8015\0")
        return board.detect(self.compatible, self.path)

    def test_only_supported_variants(self):
        for model in ("d201", "d211", "d221"):
            name = "apple," + model
            profile = self.detect(name)
            self.assertEqual(profile["compatible"], name)
            self.assertEqual(board.capabilities(profile, True)["volte"], model == "d211")
            self.assertFalse(board.capabilities(profile, False)["wifi_calling"])
        self.assertIsNone(self.detect("apple,d21"))
        self.assertIsNone(self.detect("apple,../../d211"))
        (self.path / "device").write_text("0x7560")
        self.assertIsNone(self.detect("apple,d211"))

    def test_xr_cannot_start_the_a11_loader(self):
        self.compatible.write_bytes(b"apple,n841\0apple,t8020\0")
        (self.path / "device").write_text("0x7560")
        self.assertIsNone(board.detect(self.compatible, self.path))

    def test_limited_modem(self):
        profile = {"networks": ["2g", "3g"], "voice_pcm": True, "ims": False}
        self.assertEqual(board.capabilities(profile, True),
                         {"networks": ["2g", "3g"], "volte": False, "wifi_calling": False})
        self.assertFalse(board.capabilities(None, True)["networks"])

    def test_no_raw_maintenance_commands(self):
        svc = cellulard.Service.__new__(cellulard.Service)
        svc.state = {"data_wanted": False}
        svc.set = lambda **kwargs: None
        for words in (["sms-send", "555", "QUJD", "5", "0"], ["sim-pb-probe"],
                      ["lte-manual"], ["pri-refresh"], ["airplane-cycle"]):
            with self.subTest(op=words[0]), self.assertRaises(ValueError):
                svc.command(words)
