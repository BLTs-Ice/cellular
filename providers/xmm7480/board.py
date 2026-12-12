"""Resolve only explicitly supported PCI endpoints and their board profiles."""
import json
from pathlib import Path
import re

PCI = Path("/sys/bus/pci/devices/0000:01:00.0")
COMPATIBLE = Path("/proc/device-tree/compatible")
DEVICES = Path(__file__).resolve().parents[2] / "devices"
PCM = Path("/proc/device-tree/sound/baseband")


def detect(compatible=COMPATIBLE, pci=PCI, devices=DEVICES):
    try:
        identifiers = compatible.read_bytes().split(b"\0")
        for identifier in identifiers:
            name = identifier.decode("ascii")
            if not re.fullmatch(r"apple,[a-z0-9]+", name):
                continue
            path = devices / name.split(",")[1] / "modem.json"
            if not path.is_file():
                continue
            profile = json.loads(path.read_text())
            if (profile["provider"] == "xmm7480" and profile["compatible"] == name and
                    profile["vendor"] == (pci / "vendor").read_text().strip() == "0x8086" and
                    profile["device"] == (pci / "device").read_text().strip() == "0x7480"):
                return profile
            break
    except (OSError, ValueError, KeyError, TypeError):
        pass
    return None


def capabilities(profile, ims):
    profile = profile or {}
    voice = bool(ims and profile.get("ims") and profile.get("voice_pcm"))
    networks = profile.get("networks", [])
    return {"networks": networks, "volte": voice and "4g" in networks, "wifi_calling": voice}
