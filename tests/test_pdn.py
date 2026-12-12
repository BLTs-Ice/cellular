import io
from ipaddress import IPv6Address
from pathlib import Path
import struct
import sys
from types import SimpleNamespace
import unittest
from unittest.mock import Mock, patch

from d211ims import pdn, owner, link
from d211ims.pdn import u32

sys.path[:0] = [str(Path(__file__).resolve().parents[1] / "providers" / "xmm7480" / part)
                for part in ("", "boot")]
import ari
import cellulard


def ip(value):
    return u32(2) + IPv6Address(value).packed + bytes(4)


def pco(n=2, *peers):
    buf = bytearray(1152)
    struct.pack_into("<I", buf, 232, n)
    for i, addr in enumerate(peers or ("2001:db8:1::40", "2001:db8:1::41")):
        buf[236+24*i:260+24*i] = ip(addr)
    return bytes(buf)


def fields(cid=9, apn=b"ims", **changes):
    values = {1: u32(0), 2: u32(cid), 3: u32(0xffffffff), 4: u32(0),
              5: ip("fe80::35"), 6: apn.ljust(101, b"\0"), 15: u32(1),
              21: u32(1), 22: pco()}
    values.update({int(k): v for k, v in changes.items()})
    return values


def frame(mid, values, trx=1):
    obj = ari.unpack(ari.pack(3, mid, [(k, v, 1) for k, v in values.items()], trx=trx))
    return obj, {k: v for k, v, _ in obj["tlvs"]}


class ParseTest(unittest.TestCase):
    def test_layout(self):
        raw = ari.pack(3, 258, pdn.start_fields())
        msg = ari.unpack(raw)
        self.assertEqual([(k, v) for k, v, _ in msg["tlvs"]],
                         [(1, u32(0)), (4, b"ims\0"), (5, u32(3)), (8, u32(1)),
                          (10, u32(1)), (12, u32(1)), (19, u32(1)), (20, u32(1)),
                          (23, u32(1)), (31, u32(0))])
        self.assertTrue(all(ver == 1 for _, _, ver in msg["tlvs"]))
        self.assertEqual(msg["total"], len(raw))

    def test_clipped_and_duplicate(self):
        msg = ari.pack(3, 258, pdn.start_fields())
        self.assertIsNone(ari.unpack(msg[:-1]))
        dup = ari.pack(3, 258, pdn.start_fields() + [(4, b"", 1)])
        self.assertEqual(sum(tag == 4 for tag, _, _ in ari.unpack(dup)["tlvs"]), 2)

    def test_reject_unsafe_or_unusable_address(self):
        for bad in ("::", "::1", "::ffff:1.1.1.1", "ff02::1", "fe80::1"):
            with self.subTest(bad=bad), self.assertRaises(pdn.PDNError):
                pdn.proxies({21: u32(1), 22: pco(1, bad)})

    def test_accept_preference_and_hide_values(self):
        be = pdn.activation(*frame(769, fields(apn=b"IMS")))
        self.assertEqual(be.link_local, IPv6Address("fe80::35"))
        self.assertEqual(be.pcscf, (IPv6Address("2001:db8:1::40"), IPv6Address("2001:db8:1::41")))
        self.assertEqual(repr(be), "Bearer()")
        self.assertEqual(len(pdn.proxies({21: u32(1), 22: pco(1)})), 1)

    def test_fail_closed(self):
        for f in [fields(cid=0xffffffff), fields(apn=b"internet"), fields(apn=b"ims2"),
                  fields(apn=b"ims\0other"), fields(**{"3": u32(1)}),
                  fields(**{"4": u32(1)}), fields(**{"5": ip("2001:db8::1")}),
                  fields(**{"5": ip("fe80::")}), fields(**{"15": u32(0)}),
                  fields(**{"21": u32(0)}), fields(**{"22": bytes(1151)}),
                  fields(**{"22": pco(3)}), fields(**{"22": pco(0)}),
                  fields(**{"22": pco(2, "fd00::1", "fd00::1")})]:
            with self.assertRaises(pdn.PDNError):
                pdn.activation(*frame(769, f))
        fr, f = frame(769, fields())
        fr["tlvs"].append((1, u32(0), 1))
        with self.assertRaises(pdn.PDNError):
            pdn.activation(fr, f)

    def test_unsupported_version(self):
        fr, f = frame(769, fields())
        fr["tlvs"][1] = (2, f[2], 0)
        with self.assertRaises(pdn.PDNError):
            pdn.activation(fr, f)

    def test_wont_use_wrong_address(self):
        def ips(addr, **changes):
            info = dict(family="inet6", scope="global", local=addr, **changes)
            return [{"ifname": link.DEV, "addr_info": [info]}]
        local = IPv6Address("fe80::35")
        target = "2001:db8:1::35"
        self.assertEqual(link.local_address(ips(target), local), IPv6Address(target))
        for rows in (ips("2001:db8::36"), ips(target, temporary=True),
                     ips(target, dadfailed=True), ips(target, tentative=True), []):
            self.assertIsNone(link.local_address(rows, local))

    def test_no_main_namespace(self):
        with self.assertRaisesRegex(pdn.PDNError, "namespace-required"), \
                patch.object(link.os, "stat", return_value=SimpleNamespace(st_ino=5)), \
                patch.object(link, "ip") as run:
            link.run_link(pdn.activation(*frame(769, fields())), None)
        run.assert_not_called()

    def test_d211_empty_namespace(self):
        lo = {"ifname": "lo", "flags": ["LOOPBACK"]}
        sit = {"ifname": "sit0", "flags": ["NOARP"], "linkinfo": {"info_kind": "sit"}}
        self.assertTrue(link.empty_namespace([lo]))
        self.assertTrue(link.empty_namespace([sit, lo]))
        self.assertFalse(link.empty_namespace([lo, dict(sit, flags=["UP"])]))
        self.assertFalse(link.empty_namespace([lo, dict(sit, linkinfo={"info_kind": "wwan"})]))
        self.assertFalse(link.empty_namespace([lo, {"ifname": "wlan0"}]))
        self.assertFalse(link.empty_namespace([lo, {"ifname": "wwan0"}]))
        self.assertFalse(link.empty_namespace([sit]))
        self.assertFalse(link.empty_namespace([lo, lo]))

    def test_child_does_not_leak_unknown_errors(self):
        fake = SimpleNamespace(returncode=1, stdout=io.StringIO("2001:db8::1"))
        self.assertEqual(link.result(fake), "link-worker-failed")


class Peer:
    """An in-memory test of the real ARI packing, request and receive loop."""
    def __init__(self):
        self.port = cellulard.Port(0, self)
        self.fd = 0
        self.starting_cid = self.stop_pending = None
        self.generation = self.port.generation
        self.stop_book = {}
        self.port.activations[2] = (0, None, [])
        self.port.accepted_cid = 2
        self.active = 2
        self.good = True
        self.early = False
        self.new = 9
        self.calls = []
        self.start_rc = self.bind_rc = self.stop_rc = 0
        self.indications = [frame(769, fields())[0]]
        self.bind_events = []
        self.stop_events = []
        self.queued = []
        self.port.read = self.read
        self.s = pdn.Session(self.port, lambda: self.active, lambda: self.good, cellulard.cc.Control.request)

    def read(self, deadline):
        if not self.queued:
            raise TimeoutError()
        return self.queued.pop(0)

    def write(self, fd, data):
        obj = ari.unpack(data)
        f = {k: v for k, v, _ in obj["tlvs"]}
        self.calls.append((obj["id"], f))
        trx = obj["trx"]
        if obj["id"] == 258:
            resp = frame(514, {1: u32(0), 3: u32(self.start_rc), 5: u32(self.new)}, trx)[0]
            self.queued.extend(self.indications+[resp] if self.early else [resp]+self.indications)
        elif obj["id"] == 264:
            self.queued.extend(self.bind_events)
            self.queued.append(frame(520, {1: u32(0), 3: u32(self.bind_rc)}, trx)[0])
        else:
            self.queued.extend(self.stop_events)
            self.queued.append(frame(515, {1: u32(0), 3: u32(self.stop_rc), 5: u32(self.new)}, trx)[0])
        return len(data)

    def observe_stop(self, *args):
        pass

    def indication(self, frame, fields):
        self.s.observe(frame, fields)


class LifecycleTest(unittest.TestCase):
    def setUp(self):
        self.p = Peer()
        self.s = self.p.s
        self.enterContext(patch.object(cellulard.os, "write", self.p.write))

    def test_success(self):
        self.assertEqual(self.s.start().cid, 9)
        self.assertEqual(self.s.finish(), "released")
        self.assertEqual(self.s.finish(), "released")
        self.assertEqual([k for k, _ in self.p.calls], [258, 264, 259])
        self.assertEqual(self.p.calls[1][1], {1: u32(0), 3: u32(9), 4: u32(1)})
        self.assertEqual(self.p.calls[2][1], {1: u32(0), 3: u32(9), 5: u32(0), 6: u32(255)})
        self.assertEqual(set(self.p.port.activations), {2})

    def test_preceding_activation(self):
        self.p.early = True
        self.assertEqual(self.s.start().cid, 9)

    def test_internet_cid(self):
        self.p.new = 2
        with self.assertRaisesRegex(pdn.PDNError, "conflict"):
            self.s.start()
        self.assertEqual(self.s.finish(), "unconfirmed")
        self.assertEqual(len(self.p.calls), 1)

    def test_activation_wrong_apn(self):
        self.p.indications = [frame(769, fields(apn=b"internet"))[0]]
        with self.assertRaisesRegex(pdn.PDNError, "conflict"):
            self.s.start()
        self.s.finish()
        self.assertEqual(len(self.p.calls), 1)

    def test_changed_internet(self):
        self.s.start()
        self.p.active = 9
        self.assertEqual(self.s.finish(), "ownership-lost")
        self.assertEqual(len(self.p.calls), 2)

    def test_cid_reused_at_bind(self):
        self.p.bind_events = [frame(769, fields(apn=b"internet"))[0]]
        with self.assertRaises(pdn.PDNError):
            self.s.start()
        self.assertEqual(self.s.finish(), "ownership-lost")
        self.assertEqual(len(self.p.calls), 2)

    def test_modem_stop(self):
        self.p.bind_events = [frame(770, {1: u32(0), 2: u32(9)})[0]]
        with self.assertRaisesRegex(pdn.PDNError, "state-changed"):
            self.s.start()
        self.assertEqual(self.s.finish(), "released")
        self.assertEqual(len(self.p.calls), 2)

    def test_start_refused(self):
        self.p.start_rc = 1
        with self.assertRaisesRegex(pdn.PDNError, "start-refused"):
            self.s.start()
        self.s.finish()
        self.assertEqual(len(self.p.calls), 1)

    def test_bind_refused(self):
        self.p.bind_rc = 1
        with self.assertRaisesRegex(pdn.PDNError, "bind-refused"):
            self.s.start()
        self.assertEqual(self.s.finish(), "released")
        self.assertEqual(len(self.p.calls), 3)

    def test_malformed_pco_after_positive_cid_and_apn(self):
        self.p.indications = [frame(769, fields(**{"22": bytes(1152)}))[0]]
        with self.assertRaisesRegex(pdn.PDNError, "unexpected-proxy-count"):
            self.s.start()
        self.assertEqual(self.s.finish(), "released")
        self.assertEqual([i for i, _ in self.p.calls], [258, 259])

    def test_missing_indication(self):
        self.p.indications = []
        with self.assertRaises(TimeoutError):
            self.s.start()
        self.s.finish()
        self.assertEqual(len(self.p.calls), 1)

    def test_stop_refused_is_not_repeated(self):
        self.p.stop_rc = 1
        self.s.start()
        with self.assertRaisesRegex(pdn.PDNError, "stop-refused"):
            self.s.finish()
        self.assertEqual(self.s.finish(), "ownership-lost")
        self.assertEqual(len(self.p.calls), 3)

    def test_cannot_start_when_busy(self):
        self.p.good = False
        with self.assertRaisesRegex(pdn.PDNError, "not-ready"):
            self.s.start()
        self.assertEqual(self.p.calls, [])

    def test_root_only(self):
        cls = owner.extend(cellulard)
        obj = cls.__new__(cls)
        with self.assertRaisesRegex(pdn.PDNError, "root-required"):
            obj.command(owner.CHECK)
        self.assertEqual(self.p.calls, [])
