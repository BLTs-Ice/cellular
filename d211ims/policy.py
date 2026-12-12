"""Opt-in IMS access preference. No dial or SIM I/O in this module."""
from dataclasses import dataclass
import json
from pathlib import Path

SETTINGS = Path("/var/lib/d211-cellular/ims.json")
LTE = "volte"
WIFI = "wificalling"
PATHS = (LTE, WIFI)
BLOCKED = frozenset({
    "usim-denied", "usim-network-auth", "usim-unsupported", "usim-input",
    "usim-rejected", "usim-bad-response", "sip-identity", "sip-realm",
    "sip-403", "protected-403", "protected-401", "sip-security", "sip-auth-method",
    "wifi-certificate", "wifi-identity", "wifi-wrong-gateway", "wifi-peer-bad-msk",
    "wifi-peer-eap-failure", "wifi-peer-reject-first", "wifi-peer-reject-later",
    "wifi-auth-refused", "wifi-no-trust", "wifi-peer-no-proof", "wifi-peer-no-id",
    "wifi-profile", "cid-conflict", "response-invalid", "mux-in-use",
})


@dataclass(frozen=True)
class Preference:
    volte: bool = False
    wifi: bool = False

    @classmethod
    def read(cls, path=SETTINGS):
        try:
            raw = json.loads(path.read_text())
            if type(raw) is dict and set(raw)=={"volte","wifi"}:
                return cls(raw["volte"] is True,raw["wifi"] is True)
        except (ValueError,OSError):
            pass
        return cls()

    def available(self, access):
        return self.wifi if access==WIFI else self.volte if access==LTE else False

    def change(self, key, value):
        if key not in ("wifi","volte") or value not in ("on","off"):
            raise ValueError("unsupported setting")
        return Preference(**{**vars(self),key:value=="on"})


class Access:
    """Keep the current call on its own bearer. Prefer working Wi-Fi when idle."""
    def __init__(self):
        self.hold = set()
        self.after = {k:0.0 for k in PATHS}
        self.failures = {k:0 for k in PATHS}

    def reset(self, path):
        self.hold.discard(path)
        self.after[path] = 0.0
        self.failures[path] = 0

    def failed(self, path, now, reason, release):
        # Never hammer an unprovisioned subscriber or re-use a questionable CID.
        if (reason in BLOCKED or
                (path == LTE and release in ("unconfirmed", "ownership-lost"))):
            self.hold.add(path)
        self.failures[path] = min(8, self.failures[path]+1)
        delay = min(1800, 30 * (2 ** (self.failures[path]-1)))
        if reason in ("sip-throttle", "sip-503", "protected-503"):
            delay = max(delay, 600)
        self.after[path] = now + delay

    def choose(self, prefs, now, wifi, lte, current="", in_call=False):
        if in_call:
            return current
        for path, up in ((WIFI,wifi),(LTE,lte)):
            if (up and prefs.available(path) and path not in self.hold
                    and now>=self.after[path]):
                return path
        return ""
