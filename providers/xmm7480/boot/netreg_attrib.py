#!/usr/bin/env python3
"""Encode an ARI subscription to IBINetRegistrationInfoIndCb."""
import struct

import ari


def registration_request(seq, trx, *, data_activation=False, data_stopped=False):
    """Subscribe to network status, optionally including data activation."""
    if not 0 <= seq < 2048 or not 0 <= trx < 32768:
        raise ValueError("seq must fit 11 bits and trx must fit 15 bits")

    # AriHostRt::RegAllIndications builds two header words, 500 uint32
    # indication IDs, a uint16 count, two padding bytes and a final word.
    # Its entry IDs use the ARI message-definition bit positions.
    indication_ids = [(7 << 26) | (769 << 15)]
    if data_activation:
        indication_ids.append((3 << 26) | (769 << 15))
    if data_stopped:
        indication_ids.append((3 << 26) | (770 << 15))
    params = bytearray(2016)
    struct.pack_into("<II", params, 0, 1, 2)
    for index, identifier in enumerate(indication_ids):
        struct.pack_into("<I", params, 8 + index * 4, identifier)
    struct.pack_into("<H2xI", params, 2008, len(indication_ids), 0x7fffffff)
    return ari.pack(1, 18, [(1, params, 0)], seq=seq, trx=trx)
