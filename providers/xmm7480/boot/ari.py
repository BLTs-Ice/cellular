"""ARI framing for the XMM7480.

Field layout follows the open documentation from seemoo-lab/aristoteles.
"""


def pack(group, mid, tlvs=(), seq=0, trx=0):
    body = b''
    for tid, data, *ver in tlvs:
        v = ver[0] if ver else 0
        n = len(data)
        body += bytes([(tid & 0x7f) << 1, ((tid >> 7) & 0x1f) | (v << 5), (n & 0x3f) << 2, n >> 6]) + data
    n = len(body)
    h = bytearray(12)
    h[0:4] = b'\xde\xc0\x7e\xab'
    h[4] = (group & 0x1f) << 3
    h[5] = ((group >> 5) & 1) | ((seq & 0x7f) << 1)
    h[6] = ((seq >> 7) & 1) | ((n & 0x7f) << 1)
    h[7] = n >> 7
    h[8] = ((seq >> 8) & 7) | ((mid & 3) << 6)
    h[9] = mid >> 2
    h[10] = (trx & 0x7f) << 1
    h[11] = trx >> 7
    return bytes(h) + body

def unpack(d):
    if len(d) < 12 or d[0:4] != b'\xde\xc0\x7e\xab': return None
    group = (d[4] >> 3) | ((d[5] & 1) << 5)
    seq = (d[5] >> 1) | ((d[6] & 1) << 7) | ((d[8] & 7) << 8)
    n = (d[6] >> 1) | (d[7] << 7)
    mid = (d[8] >> 6) | (d[9] << 2)
    trx = (d[10] >> 1) | (d[11] << 7)
    if len(d) != 12 + n:
        return None
    tlvs = []
    p = 12
    while p + 4 <= 12 + n and p + 4 <= len(d):
        tid = (d[p] >> 1) | ((d[p + 1] & 0x1f) << 7)
        ver = d[p + 1] >> 5
        ln = (d[p + 2] >> 2) | (d[p + 3] << 6)
        if p + 4 + ln > len(d):
            return None
        tlvs.append((tid, d[p + 4:p + 4 + ln], ver))
        p += 4 + ln
    if p != len(d):
        return None
    return dict(group=group, id=mid, seq=seq, trx=trx, len=n, tlvs=tlvs, total=12 + n)
