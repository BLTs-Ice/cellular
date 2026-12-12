"""Load an already authorized XMM7480 firmware bundle through its WWAN port.

The modem validates the signed inputs. No flash writes, saved responses,
user-selected filenames or command interface are provided here.
"""
import fcntl
import functools
import operator
import os
from pathlib import Path
import select
import stat
import struct
import time

import board

DIRECTORY = Path("/var/lib/d211-cellular/firmware")
DEVICE = board.ROM
MIB = 1024 * 1024
WRITE_SIZE = MIB // 2
ENVELOPES = {"calib.nvm": "bbcl", "bbpac.der": "bbpc"}
BINARY = {"dynamic.nvm", "static.nvm", "prov.der", "bbcfg.bin", *ENVELOPES}
IMAGES = {name + ".elf" for name in
          ("SYS_SW", "2GFW", "3GFW", "TDSFW", "LTEFW", "RFFW", "Debug_info", "AudioFW")}
INPUTS = BINARY | IMAGES | {"bbticket.der", "psi_ram.bin", "ebl.bin"}


def private(path, *, directory=False):
    meta = path.lstat()
    kind = stat.S_ISDIR if directory else stat.S_ISREG
    if meta.st_uid or meta.st_mode & 0o077 or not kind(meta.st_mode):
        raise PermissionError("expected a private root-owned firmware bundle")
    return meta.st_size


def read_activation(path):
    """Read a private, regular file with a hard cap on the wire field."""
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK | os.O_CLOEXEC)
    try:
        meta = os.fstat(fd)
        if not stat.S_ISREG(meta.st_mode) or meta.st_uid != 0 or meta.st_mode & 0o077:
            raise ValueError("expected a private root-owned activation file")
        if not 0 < meta.st_size <= 2048:
            raise ValueError("invalid activation file size")
        data = os.read(fd, 2049)
        if len(data) != meta.st_size:
            raise ValueError("activation file changed during read")
        return data
    finally:
        os.close(fd)


def bundle(folder=DIRECTORY):
    private(folder, directory=True)
    private(folder / "ios", directory=True)
    inputs = {}
    total = 0
    for name in sorted(INPUTS):
        tag = ENVELOPES.get(name)
        path = folder / tag if tag else folder / "ios" / name
        size = private(path)
        total += size
        limit = {"bbticket.der": 65535, "psi_ram.bin": MIB, "ebl.bin": 8 * MIB}
        if not 0 < size <= limit.get(name, 64 * MIB) or total > 160 * MIB:
            raise ValueError("unexpected firmware size")
        data = path.read_bytes()
        if len(data) != size:
            raise ValueError("firmware changed during read")
        if tag:
            pos = 0
            for label in (b"comb", b"fdrd", b"IMG4", b"IM4P", tag.encode()):
                index = data.find(label, pos, 256)
                if index < 0:
                    raise ValueError("expected an intact factory envelope")
                pos = index + len(label)
        inputs[name] = struct.pack("<II", 1, size) + data if name in BINARY else data
    return inputs


class Channel:
    def __init__(self, fd):
        self.fd = fd
        self.buffer = bytearray()
        self.deadline = time.monotonic() + 100

    def write(self, data):
        for offset in range(0, len(data), WRITE_SIZE):
            part = data[offset:offset + WRITE_SIZE]
            if time.monotonic() >= self.deadline:
                raise TimeoutError
            if os.write(self.fd, part) != len(part):
                raise OSError("short WWAN boot write")

    def read(self, count):
        while len(self.buffer) < count:
            remaining = min(self.deadline - time.monotonic(), 12)
            if remaining <= 0 or not select.select([self.fd], [], [], remaining)[0]:
                raise TimeoutError
            data = os.read(self.fd, 65536)
            if not data:
                raise EOFError
            self.buffer.extend(data)
        result = bytes(self.buffer[:count])
        del self.buffer[:count]
        return result


def command(pipe, code):
    pipe.write(struct.pack("<IHH", 0, code, code))


def word(pipe):
    return struct.unpack("<H", pipe.read(2))[0]


def read_request(packet, layout):
    if not 12 < len(packet) <= 140:
        raise ValueError("invalid image request")
    fields = struct.unpack_from("<III", packet)
    if layout is None:
        # The first request starts at zero. Infer the field order only once.
        indices = [j for j in range(3) if fields[j] == len(packet) - 12]
        if not indices:
            raise ValueError("bad filename size")
        index = indices[-1]
        other = [j for j in range(3) if j != index]
        if fields[other[0]]:
            other.reverse()
        if fields[other[0]]:
            raise ValueError("no initial offset")
        layout = (*other, index)
    offset, count, size = (fields[j] for j in layout)
    name = packet[12:].rstrip(b"\0").decode("ascii")
    # The D211 loader requests the entire main image (about 30 MiB) in
    # one request. Keep the smaller limit for every other file.
    limit = (32 if name == "SYS_SW.elf" else 8) * MIB
    if (size != len(packet) - 12 or name not in BINARY | IMAGES or
            not 0 < count <= limit or offset + count > 64 * MIB):
        raise ValueError("unexpected firmware read")
    return layout, name, offset, count


def send(pipe, inputs):
    pipe.write(inputs["psi_ram.bin"])
    mode = word(pipe)
    if mode == 0x01CE:
        command(pipe, 0xEE)
        pipe.read(0x4C)  # personalization challenge, never written to disk
        ticket = inputs["bbticket.der"]
        pipe.write(struct.pack("<H", len(ticket)) + ticket)
        _, _, hashes = struct.unpack("<HHI", pipe.read(8))
        if hashes > 1024:
            raise ValueError("invalid ticket response")
        pipe.read(hashes * 0x60)
        pipe.write(struct.pack("<H", 0x0EC1))
    elif mode != 0xDD01:
        raise ValueError("unknown loader mode")
    loader = inputs["ebl.bin"]
    command(pipe, 2)
    if word(pipe) != 0xAA00:
        raise ValueError("loader request rejected")
    pipe.write(struct.pack("<I", len(loader)))
    if word(pipe) != 0xCCCC:
        raise ValueError("loader length rejected")
    pipe.write(loader)
    pipe.write(bytes([functools.reduce(operator.xor, loader, 0)]))
    if pipe.read(2)[1] != 0xA5:
        raise ValueError("loader rejected")

    started = False
    layout = None
    remaining = 256 * MIB
    for _ in range(32768):
        kind, length = struct.unpack("<II", pipe.read(8))
        if length > 4096:
            raise ValueError("invalid loader packet")
        payload = pipe.read(length)
        if kind == 1 and not started:
            pipe.write(struct.pack("<II4I", 2, 16, 0, 0, 0, 0))
            started = True
        elif kind == 3 and started:
            layout, name, offset, count = read_request(payload, layout)
            remaining -= count
            if remaining < 0:
                raise ValueError("image transfer limit")
            # Bound temporary storage even when a read extends past EOF.
            image = inputs[name]
            end = offset + count
            for begin in range(offset, end, WRITE_SIZE):
                stop = min(begin + WRITE_SIZE, end)
                pipe.write(image[begin:stop].ljust(stop - begin, b"\xff"))
        elif kind == 4 and layout and length >= 4:
            status, = struct.unpack_from("<I", payload)
            pipe.write(struct.pack("<II", 5, 0))
            if status != 0x100:
                raise ValueError("signed firmware rejected")
            return
        else:
            raise ValueError("invalid loader sequence")
    raise ValueError("too many firmware requests")


def boot():
    inputs = bundle()
    fd = board.open_port(DEVICE)
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        send(Channel(fd), inputs)
    finally:
        os.close(fd)
