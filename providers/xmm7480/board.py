"""Resolve only explicitly supported PCI endpoints and their board profiles."""
import json
import os
from pathlib import Path
import re
import stat

PCI = Path("/sys/bus/pci/devices/0000:01:00.0")
COMPATIBLE = Path("/proc/device-tree/compatible")
DEVICES = Path(__file__).resolve().parents[2] / "devices"
PCM = Path("/proc/device-tree/sound/baseband")
WWAN = Path("/sys/class/wwan")
IOSM = Path("/sys/module/iosm")
ROM = Path("/dev/wwan0xmmboot0")
RPC = Path("/dev/wwan0xmmrpc0")


def valid_profile(profile, name):
    if not isinstance(profile, dict):
        return False
    networks = profile.get("networks")
    return (profile.get("provider") == "xmm7480" and profile.get("compatible") == name
            and profile.get("vendor") == "0x8086" and profile.get("device") == "0x7480"
            and networks in (["2g"], ["2g", "3g"], ["2g", "3g", "4g"])
            and type(profile.get("ims")) is bool and type(profile.get("voice_pcm")) is bool
            and (not profile["ims"] or profile["voice_pcm"])
            and isinstance(profile.get("pri"), str)
            and re.fullmatch(r"overrides_D[0-9]+(?:_D[0-9]+)*", profile["pri"]) is not None)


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
            if (valid_profile(profile, name)
                    and profile["vendor"] == (pci / "vendor").read_text().strip()
                    and profile["device"] == (pci / "device").read_text().strip()):
                return profile
            break
    except (OSError, ValueError, KeyError, TypeError):
        pass
    return None


def driver_bound():
    try:
        return (PCI / "driver/module").resolve(strict=True) == IOSM
    except (OSError, RuntimeError):
        return False


def port_number(path):
    """Match the WWAN class entry to this PCI endpoint, never just its name."""
    path = Path(path)
    if path not in (ROM, RPC) or not driver_bound():
        return None
    try:
        node = (WWAN / path.name).resolve(strict=True)
        if PCI.resolve(strict=True) not in node.parents:
            return None
        major, minor = (node / "dev").read_text().strip().split(":")
        return os.makedev(int(major), int(minor))
    except (OSError, RuntimeError, ValueError, OverflowError):
        return None


def matches(node, number):
    return number is not None and stat.S_ISCHR(node.st_mode) and node.st_rdev == number


def port_present(path):
    try:
        return matches(Path(path).lstat(), port_number(path))
    except OSError:
        return False


def open_port(path):
    """Check the board and node before opening, then verify the actual descriptor."""
    path = Path(path)
    if detect() is None or not port_present(path):
        raise OSError("unrecognized XMM7480 endpoint")
    flags = os.O_RDWR | os.O_CLOEXEC | os.O_NOFOLLOW
    if path == RPC:
        flags |= os.O_NONBLOCK
    fd = os.open(path, flags)
    try:
        if not matches(os.fstat(fd), port_number(path)):
            raise OSError("XMM7480 endpoint changed")
        return fd
    except BaseException:
        os.close(fd)
        raise


def capabilities(profile, ims):
    profile = profile or {}
    voice = bool(ims and profile.get("ims") and profile.get("voice_pcm"))
    networks = profile.get("networks", [])
    return {"networks": networks, "volte": voice and "4g" in networks, "wifi_calling": voice}
