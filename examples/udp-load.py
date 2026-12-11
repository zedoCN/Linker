#!/usr/bin/env python3
"""Measure a paced stream of full UDP echo datagrams through a game mapping."""

import argparse
import asyncio
import json
import math
import random
import secrets
import struct

# Match the LKUP tag parsed by udp-probe serve.
MAGIC = b"LKUP"
HEADER = struct.Struct("!4s8sII")
MAX_BYTES = 64 * 1024 * 1024
DELIVERY_DEADLINES_MS = (50, 100, 200)


class Source(asyncio.DatagramProtocol):
    def __init__(self, index, marker, size, deadline):
        self.index = index
        self.marker = marker
        self.deadline = deadline
        self.pattern = random.Random(index).randbytes(size - HEADER.size)
        self.transport = None
        self.sent = []
        self.samples = {}
        self.in_window = 0
        self.duplicates = 0
        self.mismatches = 0
        self.socket_errors = 0

    def connection_made(self, transport):
        self.transport = transport

    def packet(self, sequence):
        return HEADER.pack(MAGIC, self.marker, self.index, sequence) + self.pattern

    def datagram_received(self, data, _address):
        arrived = asyncio.get_running_loop().time()
        if len(data) < HEADER.size:
            self.mismatches += 1
            return
        magic, marker, source, sequence = HEADER.unpack_from(data)
        if (
            magic != MAGIC
            or marker != self.marker
            or source != self.index
            or sequence >= len(self.sent)
            or data != self.packet(sequence)
        ):
            self.mismatches += 1
            return
        if sequence in self.samples:
            self.duplicates += 1
            return
        self.samples[sequence] = (arrived - self.sent[sequence]) * 1000
        if arrived < self.deadline:
            self.in_window += 1

    def error_received(self, _error):
        self.socket_errors += 1

    async def send(self, start, pps):
        clock = asyncio.get_running_loop().time
        sequence = 0
        while True:
            scheduled = start + sequence / pps
            if scheduled >= self.deadline:
                return
            await asyncio.sleep(max(0, scheduled - clock()))
            packet = self.packet(sequence)
            now = clock()
            if now >= self.deadline:
                return
            self.sent.append(now)
            self.transport.sendto(packet)
            sequence += 1


def percentile(samples, fraction):
    if not samples:
        return None
    return round(samples[math.ceil(len(samples) * fraction) - 1], 3)


def deadline_delivery(samples, sent):
    result = {}
    for deadline in DELIVERY_DEADLINES_MS:
        received = sum(delay <= deadline for delay in samples)
        result[str(deadline)] = {
            "received": received,
            "percent": round(100 * received / sent, 3) if sent else None,
        }
    return result


def step_delivery(samples, step):
    """Group by original send time, retaining missing and late messages."""
    summary = {}
    for name, low, high in [
        ("before", float("-inf"), step),
        ("first_2s", step, step + 2),
        ("after_2s", step + 2, float("inf")),
    ]:
        values = [delay for when, delay in samples if low <= when < high]
        delays = sorted(delay for delay in values if delay is not None)
        summary[name] = {
            "sent": len(values), "received": len(delays),
            "rtt_p95_ms": percentile(delays, 0.95), "rtt_max_ms": percentile(delays, 1),
            "delivery_within_ms": deadline_delivery(delays, len(values)),
        }
    return summary


async def probe(host, port, seconds, pps, sources, size, drain, *, start=None, marker=None, step=None):
    loop = asyncio.get_running_loop()
    if marker is None:
        marker = secrets.token_bytes(8)
    drain = max(drain, DELIVERY_DEADLINES_MS[-1] / 1000)
    flows = []
    try:
        for index in range(sources):
            _, flow = await loop.create_datagram_endpoint(
                lambda: Source(index, marker, size, 0),
                remote_addr=(host, port),
            )
            flows.append(flow)
        if start is None:
            start = loop.time() + 0.02
        elif start <= loop.time():
            raise RuntimeError("UDP sources were not ready before the measurement window")
        for flow in flows:
            flow.deadline = start + seconds
        await asyncio.gather(
            *(flow.send(start + index / (pps * sources), pps) for index, flow in enumerate(flows))
        )
        await asyncio.sleep(max(0, start + seconds + drain - loop.time()))
        delays = sorted(delay for flow in flows for delay in flow.samples.values())
        sent = sum(len(flow.sent) for flow in flows)
        in_window = sum(flow.in_window for flow in flows)
        result = {
            "seconds": seconds,
            "drain_ms": round(drain * 1000),
            "sources": sources,
            "size": size,
            "sent": sent,
            "received": len(delays),
            "received_in_window": in_window,
            "missing": sent - len(delays),
            "loss_percent": round(100 * (sent - len(delays)) / sent, 3) if sent else None,
            "offered_Bps_per_direction": round(sent * size / seconds),
            "goodput_Bps_per_direction": round(in_window * size / seconds),
            "rtt_p50_ms": percentile(delays, 0.50),
            "rtt_p95_ms": percentile(delays, 0.95),
            "rtt_max_ms": percentile(delays, 1),
            "delivery_within_ms": deadline_delivery(delays, sent),
            "duplicate": sum(flow.duplicates for flow in flows),
            "mismatch": sum(flow.mismatches for flow in flows),
            "socket_errors": sum(flow.socket_errors for flow in flows),
            "per_source": [
                {
                    "sent": len(flow.sent),
                    "received": len(flow.samples),
                    "delivery_within_ms": deadline_delivery(flow.samples.values(), len(flow.sent)),
                }
                for flow in flows
            ],
        }
        if step is not None:
            result["step"] = step_delivery([
                (when, flow.samples.get(i)) for flow in flows for i, when in enumerate(flow.sent)
            ], step)
        return result
    finally:
        for flow in flows:
            flow.transport.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host")
    parser.add_argument("port", type=int)
    parser.add_argument("--seconds", type=int, default=8)
    parser.add_argument("--pps", type=int, default=150, help="packets per second per source")
    parser.add_argument("--sources", type=int, default=3)
    parser.add_argument("--size", type=int, default=900)
    parser.add_argument("--drain-ms", type=int, default=800, help="receive grace period (at least 200 ms)")
    args = parser.parse_args()
    if not (
        1 <= args.port <= 65535
        and 1 <= args.seconds <= 30
        and 1 <= args.pps <= 1000
        and 1 <= args.sources <= 8
        and HEADER.size <= args.size <= 8192
        and 0 <= args.drain_ms <= 5000
        and args.seconds * args.pps * args.sources * args.size <= MAX_BYTES
    ):
        parser.error("invalid settings or per-run payload exceeds 64 MiB")
    result = asyncio.run(
        probe(
            args.host, args.port, args.seconds, args.pps, args.sources, args.size,
            args.drain_ms / 1000,
        )
    )
    print(json.dumps(result, separators=(",", ":")))
    return int(not result["received"] or result["mismatch"] != 0)


if __name__ == "__main__":
    raise SystemExit(main())
