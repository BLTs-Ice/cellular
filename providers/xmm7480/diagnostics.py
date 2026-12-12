"""Read a small allowlist of local facts without opening a modem or a socket."""
import json
from pathlib import Path
import stat

import board


def _present(node, kind):
    try:
        return kind(node.stat().st_mode)
    except OSError:
        return False


def _status(path):
    # The full service snapshot, errors and arbitrary strings stay private.
    try:
        if path.stat().st_size > 65536 or not path.is_file():
            return {}
        data = json.loads(path.read_bytes())
        if not isinstance(data, dict):
            return {}
    except (OSError, ValueError):
        return {}
    fields = ("modem", "registered", "data", "reachable", "ims_volte", "ims_wifi")
    safe = {key: data[key] for key in fields if type(data.get(key)) is bool}
    if data.get("rat") in ("2G", "3G", "4G"):
        safe["rat"] = data["rat"]
    if data.get("ims") in ("volte", "wificalling"):
        safe["ims"] = data["ims"]
    return safe


def report(root=Path("/")):
    """An offline report. A missing requirement does not trigger a repair."""
    profile = board.detect()
    bound = bool(profile and board.driver_bound())
    boot = bound and board.port_present(board.ROM)
    rpc = bound and board.port_present(board.RPC)
    phase = "runtime" if rpc else "rom" if boot else "unavailable"
    run = root / "run/d211-cellular"
    control = _present(run / "control.sock", stat.S_ISSOCK)
    try:
        pcm = any("Baseband" in line and "playback" in line and "capture" in line
                  for line in (root / "proc/asound/pcm").read_text().splitlines())
    except (OSError, UnicodeError):
        pcm = False
    return {
        "board": profile["compatible"] if profile else "unsupported-or-undetected",
        "networks": profile["networks"] if profile else [],
        "iosm": bound,
        "port": phase,
        "duplex_baseband_pcm": pcm,
        "xfrm": (root / "proc/net/xfrm_stat").is_file(),
        "tun": _present(root / "dev/net/tun", stat.S_ISCHR),
        "enabled_marker": (root / "etc/cellular/enabled").is_file(),
        "control_socket": control,
        "service": _status(run / "status.json") if control else {},
    }
