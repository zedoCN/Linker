#!/usr/bin/env python3
"""Measure overlapping TCP and UDP loads through a local Linker room.

Build linker and linker-relay with cargo build --release --locked --bins.
Requires Python 3.9+ and openssl. Use --bin-dir to compare previous builds.
"""

import argparse
import asyncio
import errno
from collections import deque
import http.client
import importlib.util
import json
from pathlib import Path
import random
import re
import secrets
import struct
import subprocess
import sys
import tempfile


sys.dont_write_bytecode = True
spec = importlib.util.spec_from_file_location("udp_load", Path(__file__).with_name("udp-load.py"))
udp_load = importlib.util.module_from_spec(spec)
spec.loader.exec_module(udp_load)

LOOPBACK = "127.0.0.1"
TCP_BLOCK_BYTES = 8192
TCP_STREAM_ID = struct.Struct("!I")
TCP_HEADER = struct.Struct("!IQ")
TCP_BODY = random.Random(0).randbytes(TCP_BLOCK_BYTES - TCP_HEADER.size)
TCP_IN_FLIGHT = 8
INTERACTIVE_ID = 0xFFFFFFFF
ADDRESS = re.compile(r"127\.0\.0\.1:[0-9]+")
DRAIN_SECONDS = 0.8


class Client:
    def __init__(self, address):
        self.address = address
        self.cookie = None
        self.request("/")

    def request(self, path, body=None):
        connection = http.client.HTTPConnection(self.address, timeout=15)
        try:
            headers = {}
            if self.cookie:
                headers["Cookie"] = self.cookie
            if body is not None:
                headers.update(Origin=f"http://{self.address}", **{"Content-Type": "application/json"})
            connection.request(
                "GET" if body is None else "POST", path,
                None if body is None else json.dumps(body), headers,
            )
            response = connection.getresponse()
            if response.status >= 300:
                raise RuntimeError(f"Linker {path} returned HTTP {response.status}")
            if path == "/":
                self.cookie = response.getheader("Set-Cookie").split(";", 1)[0]
            data = response.read()
            return json.loads(data) if path != "/" and data else None
        finally:
            connection.close()


async def start_process(processes, command):
    process = await asyncio.create_subprocess_exec(
        *command, stdout=asyncio.subprocess.PIPE, stderr=asyncio.subprocess.DEVNULL,
    )
    processes.append(process)
    line = await asyncio.wait_for(process.stdout.readline(), 5)
    address = ADDRESS.search(line.decode(errors="replace"))
    if not address:
        raise RuntimeError(f"{Path(command[0]).name} did not announce its loopback address")
    return address[0]


def create_certificate(directory):
    config = directory / "openssl.cnf"
    config.write_text(
        "[req]\nprompt = no\ndistinguished_name = dn\nx509_extensions = ext\n"
        "[dn]\nCN = Linker loopback benchmark\n[ext]\nsubjectAltName = IP:127.0.0.1\n"
    )
    cert, key = directory / "relay.pem", directory / "relay.key"
    subprocess.run(
        ["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
         "-nodes", "-days", "1", "-config", config, "-out", cert, "-keyout", key],
        stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True, timeout=10,
    )
    return cert, key


def checked_link(client, side, expected):
    room = client.request("/api/status")["latest"]["room"]
    if (
        room is None or not room["online"] or room["role"] != side
        or room["link"]["path"] != expected or room["link"]["wire_epoch"] is None
        or len(room["members"]) != 1 or not room["members"][0]["online"]
    ):
        raise RuntimeError(f"{side} did not keep one online member on {expected}")
    member = room["members"][0]
    return room["link"]["wire_epoch"], member["id"], member["counters"]["circuit_tag"]


def tcp_block(stream_id, sequence):
    return TCP_HEADER.pack(stream_id, sequence) + TCP_BODY


class TcpVerifier:
    def __init__(self, stream_id):
        self.stream_id = stream_id
        self.sequence = self.offset = 0
        self.block = tcp_block(stream_id, 0)

    def consume(self, data):
        end = self.offset + len(data)
        completed = end >= TCP_BLOCK_BYTES
        expected = self.block
        if completed:
            self.sequence += 1
            self.block = tcp_block(self.stream_id, self.sequence)
            expected += self.block
        if data != expected[self.offset:end]:
            raise RuntimeError("TCP echo payload mismatch")
        self.offset = end % TCP_BLOCK_BYTES
        return completed


class Echo:
    def __init__(self, args):
        self.marker = secrets.token_bytes(8)
        self.size = args.size
        self.patterns = [
            random.Random(i).randbytes(self.size - udp_load.HEADER.size)
            for i in range(args.sources)
        ]
        self.received = set()
        self.start = self.end = float("inf")
        self.tcp_bytes = self.udp_packets = self.udp_mismatches = self.tcp_mismatches = 0

    async def tcp(self, reader, writer):
        clock = asyncio.get_running_loop().time
        try:
            prefix = await reader.readexactly(TCP_STREAM_ID.size)
            if prefix == TCP_STREAM_ID.pack(INTERACTIVE_ID):
                while data := await reader.read(4096):
                    writer.write(data)
                    await writer.drain()
                return
            verifier = TcpVerifier(TCP_STREAM_ID.unpack(prefix)[0])
            data = prefix
            while data:
                arrived = clock()
                verifier.consume(data)
                if self.start <= arrived < self.end:
                    self.tcp_bytes += len(data)
                writer.write(data)
                await writer.drain()
                data = await reader.read(TCP_BLOCK_BYTES)
        except (ConnectionError, asyncio.IncompleteReadError):
            pass
        except RuntimeError:
            self.tcp_mismatches += 1
        finally:
            writer.close()

    def connection_made(self, transport):
        self.transport = transport

    def datagram_received(self, data, address):
        now = asyncio.get_running_loop().time()
        if len(data) == self.size:
            magic, marker, source, seq = udp_load.HEADER.unpack_from(data)
            if (
                magic == udp_load.MAGIC and marker == self.marker and source < len(self.patterns)
                and data[udp_load.HEADER.size:] == self.patterns[source]
            ):
                packet = (source, seq)
                if packet not in self.received:
                    self.received.add(packet)
                    if self.start <= now < self.end:
                        self.udp_packets += 1
                self.transport.sendto(data, address)
                return
        self.udp_mismatches += 1

    def error_received(self, _error):
        pass

    def connection_lost(self, _error):
        pass


async def tcp_load(address, stream_id, start, end):
    reader, writer = await asyncio.open_connection(*address)
    clock = asyncio.get_running_loop().time
    permits = asyncio.Semaphore(TCP_IN_FLIGHT)
    pending = deque()
    bytes_in_window = measured_sent = 0
    delays = []

    async def send():
        nonlocal measured_sent
        sequence = 0
        while clock() < end:
            await permits.acquire()
            block = tcp_block(stream_id, sequence)
            sent = clock()
            if sent >= end:
                return
            pending.append(sent)
            if sent >= start:
                measured_sent += 1
            writer.write(block)
            sequence += 1
            await writer.drain()

    async def receive():
        nonlocal bytes_in_window
        verifier = TcpVerifier(stream_id)
        while data := await reader.read(TCP_BLOCK_BYTES):
            arrived = clock()
            complete = verifier.consume(data)
            if start <= arrived < end:
                bytes_in_window += len(data)
            if complete:
                sent = pending.popleft()
                if sent >= start:
                    delays.append((arrived - sent) * 1000)
                permits.release()
        raise RuntimeError("TCP echo stream closed during measurement")

    tasks = [asyncio.create_task(send()), asyncio.create_task(receive())]
    try:
        await asyncio.wait_for(asyncio.gather(*tasks), max(0, end + DRAIN_SECONDS - clock()))
    except asyncio.TimeoutError:
        pass
    finally:
        for task in tasks:
            task.cancel()
        await asyncio.gather(*tasks, return_exceptions=True)
        writer.close()
        await writer.wait_closed()
    return bytes_in_window, measured_sent, delays


def endpoint(address):
    host, port = address.rsplit(":", 1)
    return host, int(port)


async def interaction(address, start, end, step):
    """Independent fixed-rate 64-byte messages, even while earlier replies are late."""
    reader, writer = await asyncio.open_connection(*address)
    writer.write(TCP_STREAM_ID.pack(INTERACTIVE_ID))
    await writer.drain()
    clock = asyncio.get_running_loop().time
    sent, delays = [], []

    async def receive():
        while True:
            data = await reader.readexactly(64)
            index = len(delays)
            if index >= len(sent) or data != index.to_bytes(64, "big"):
                raise RuntimeError("interactive TCP response mismatch")
            delays.append((clock() - sent[index]) * 1000)

    reader_task = asyncio.create_task(receive())
    try:
        due = start
        while due < end:
            await asyncio.sleep(max(0, due - clock()))
            if clock() >= end:
                break
            writer.write(len(sent).to_bytes(64, "big"))
            sent.append(clock())
            await writer.drain()
            due = max(due + 0.05, clock())
        done, _ = await asyncio.wait([reader_task], timeout=max(0, end + DRAIN_SECONDS - clock()))
        if done:
            await reader_task
    finally:
        reader_task.cancel()
        await asyncio.gather(reader_task, return_exceptions=True)
        writer.close()
        await writer.wait_closed()
    if not sent:
        raise RuntimeError("no interactive messages sent")
    result = {
        "sent": len(sent), "echoed": len(delays),
        "rtt_p95_ms": udp_load.percentile(sorted(delays), 0.95),
        "delivery_within_ms": udp_load.deadline_delivery(delays, len(sent)),
    }
    if step is not None:
        result["step"] = udp_load.step_delivery([
            (when, delays[i] if i < len(delays) else None) for i, when in enumerate(sent)
        ], step)
    return result


async def measure(args, room, echo, limiter):
    loop = asyncio.get_running_loop()
    echo.start = loop.time() + args.warmup_seconds + 0.1
    echo.end = echo.start + args.seconds
    mappings = {next(iter(m["offer"])): endpoint(m["address"]) for m in room["mappings"]}
    jobs = {}
    step = None
    if args.lane_step_kib:
        step = echo.start + args.seconds / 2
        limiter.step = (step, args.lane_step_kib * 1024)
    if args.interaction:
        jobs["interaction"] = asyncio.create_task(interaction(mappings["tcp"], echo.start, echo.end, step))
    if args.load != "udp":
        jobs["tcp"] = asyncio.gather(
            *(tcp_load(mappings["tcp"], i, echo.start, echo.end) for i in range(args.streams))
        )
    if args.load != "tcp":
        jobs["udp"] = asyncio.create_task(udp_load.probe(
            *mappings["udp"], args.seconds, args.pps, args.sources, args.size, DRAIN_SECONDS,
            start=echo.start, marker=echo.marker, step=step,
        ))
    try:
        results = dict(zip(jobs, await asyncio.gather(*jobs.values())))
    finally:
        for job in jobs.values():
            job.cancel()
        await asyncio.gather(*jobs.values(), return_exceptions=True)

    if "tcp" in results:
        tcp = results["tcp"]
        delays = sorted(delay for _, _, samples in tcp for delay in samples)
        sent = sum(sent for _, sent, _ in tcp)
        echoed_bytes = sum(size for size, _, _ in tcp)
        if echo.tcp_mismatches:
            raise RuntimeError("TCP upload payload mismatch")
        if args.load == "tcp" and not echoed_bytes:
            raise RuntimeError("TCP baseline completed without any echo bytes in the window")
        results["tcp"] = {
            "guest_to_host_goodput_Bps": round(echo.tcp_bytes / args.seconds),
            "host_to_guest_goodput_Bps": round(echoed_bytes / args.seconds),
            "block_bytes": TCP_BLOCK_BYTES,
            "blocks_sent_in_window": sent,
            "blocks_echoed_from_window": len(delays),
            "rtt_p95_ms": udp_load.percentile(delays, 0.95),
            "delivery_within_ms": udp_load.deadline_delivery(delays, sent),
        }
    if "udp" in results:
        udp = results["udp"]
        if echo.udp_mismatches or udp["mismatch"]:
            raise RuntimeError("UDP echo payload mismatch")
        udp["guest_to_host_goodput_Bps"] = round(echo.udp_packets * args.size / args.seconds)
        udp["host_to_guest_goodput_Bps"] = udp.pop("goodput_Bps_per_direction")
    return results


class LaneLimit(asyncio.DatagramProtocol):
    """Loopback only. Pass A's QUIC to the relay and pace B's TLS sockets individually."""

    def __init__(self, relay, kib):
        self.relay = endpoint(relay)
        self.rate = kib * 1024
        self.step = None
        self.host = None
        self.lanes = []
        self.tasks = set()

    async def start(self):
        self.server = await asyncio.start_server(self.bridge, LOOPBACK, 0)
        address = self.server.sockets[0].getsockname()
        try:
            self.udp, _ = await asyncio.get_running_loop().create_datagram_endpoint(
                lambda: self, local_addr=address,
            )
        except BaseException:
            self.server.close()
            raise
        return "%s:%d" % address

    def datagram_received(self, packet, peer):
        if peer == self.relay:
            if self.host:
                self.udp.sendto(packet, self.host)
        elif self.host is None or self.host == peer:
            self.host = peer
            self.udp.sendto(packet, self.relay)

    async def pump(self, reader, writer, counts, index):
        clock = asyncio.get_running_loop().time
        due = clock()
        while data := await reader.read(4096):
            # At most 1 ms of idle credit. No shared bucket between lanes or directions.
            rate = self.step[1] if self.step and clock() >= self.step[0] else self.rate
            due = max(clock() - 0.001, due) + len(data) / rate
            await asyncio.sleep(max(0, due - clock()))
            writer.write(data)
            await writer.drain()
            counts[index] += len(data)
        try:
            writer.write_eof()
        except OSError as error:
            # The other pump may have completed shutdown after our read EOF.
            if error.errno != errno.ENOTCONN:
                raise

    async def bridge(self, incoming, client):
        task = asyncio.current_task()
        self.tasks.add(task)
        counts = [0, 0]
        self.lanes.append(counts)
        upstream = None
        jobs = []
        try:
            outgoing, upstream = await asyncio.open_connection(*self.relay)
            jobs = [asyncio.create_task(self.pump(incoming, upstream, counts, 0)),
                    asyncio.create_task(self.pump(outgoing, client, counts, 1))]
            await asyncio.gather(*jobs)
        except ConnectionError:
            pass
        finally:
            for job in jobs:
                job.cancel()
            client.close()
            if upstream:
                upstream.close()
            await asyncio.gather(*jobs, return_exceptions=True)
            self.tasks.discard(task)

    async def close(self):
        self.server.close()
        self.udp.close()
        for task in self.tasks:
            task.cancel()
        await asyncio.gather(*self.tasks, return_exceptions=True)
        await self.server.wait_closed()


async def run_path(args, path):
    processes = []
    limiter = None
    with tempfile.TemporaryDirectory(prefix="linker-load-") as temporary:
        directory = Path(temporary)
        cert, key = create_certificate(directory)
        echo = Echo(args)
        udp_transport, _ = await asyncio.get_running_loop().create_datagram_endpoint(
            lambda: echo, local_addr=(LOOPBACK, 0),
        )
        try:
            async with await asyncio.start_server(echo.tcp, LOOPBACK, 0) as tcp_server:
                relay_command = [args.bin_dir / "linker-relay", f"{LOOPBACK}:0", cert, key,
                                 "16", str(args.limit_kib * 1024)]
                if args.udp_priority is not None:
                    relay_command.extend(["--udp-priority", str(args.udp_priority)])
                relay = await start_process(processes, relay_command)
                if args.lane_kib:
                    limiter = LaneLimit(relay, args.lane_kib)
                    relay = await limiter.start()
                client_command = [args.bin_dir / "linker", "--no-open", "--relay", relay,
                                  "--relay-ca", cert, "--identity"]
                host_url = await start_process(processes, [*client_command, directory / "host.key"])
                guest_command = [*client_command, directory / "guest.key"]
                if path == "mixed" and args.tcp_links is not None:
                    guest_command.extend(["--tcp-links", str(args.tcp_links)])
                guest_url = await start_process(processes, guest_command)
                host, guest = await asyncio.gather(
                    asyncio.to_thread(Client, host_url), asyncio.to_thread(Client, guest_url),
                )
                tcp_address = "%s:%d" % tcp_server.sockets[0].getsockname()
                udp_address = "%s:%d" % udp_transport.get_extra_info("sockname")
                await asyncio.to_thread(host.request, "/api/host", {
                    "relay": relay, "policy": "prefer_udp",
                    "mappings": [
                        {"tcp": {"target": tcp_address, "chunk_bytes": TCP_BLOCK_BYTES}},
                        {"udp": {"target": udp_address, "max_payload": args.size, "idle_seconds": 30}},
                    ],
                })
                invite = (await asyncio.to_thread(host.request, "/api/invite"))["invite"]
                guest_path = "tcp" if path == "mixed" else "quic"
                joined = await asyncio.to_thread(guest.request, "/api/join", {
                    "invite": invite, "uplink_kib": args.uplink_kib,
                    "policy": "tcp_only" if path == "mixed" else "prefer_udp",
                    "adaptive": {"start_kib": args.auto_start_kib, "target_ms": args.queue_target_ms,
                                 "min_kib": args.auto_min_kib or 32,
                                 **({"queue_guard": True} if args.queue_guard else {})}
                    if args.auto_start_kib else None,
                    "interactive_bytes": args.interactive_bytes, "udp_priority": args.guest_udp_priority,
                })
                async def snapshot():
                    return await asyncio.gather(
                        asyncio.to_thread(checked_link, host, "host", "quic"),
                        asyncio.to_thread(checked_link, guest, "guest", guest_path),
                    )
                before = await snapshot()
                if before[0][1:] != before[1][1:] or not before[0][2]:
                    raise RuntimeError("the two clients did not report the same room member")
                results = await measure(args, joined["room"], echo, limiter)
                if limiter:
                    if len(limiter.lanes) != (args.tcp_links or 1) or not all(
                        min(lane) > 0 for lane in limiter.lanes
                    ):
                        raise RuntimeError("unexpected number of active TCP/TLS sockets")
                    results["lane_limit_KiBps"] = args.lane_kib
                    results["lane_midpoint_KiBps"] = args.lane_step_kib
                    results["lane_bytes_including_setup_and_drain"] = limiter.lanes
                status = await asyncio.to_thread(guest.request, "/api/status")
                current = status["latest"]["room"]
                if current is None:
                    raise RuntimeError("guest lost room during measurement")
                counters = current["members"][0]["counters"]
                if args.interactive_bytes or args.auto_start_kib or args.guest_udp_priority != 60:
                    config = current.get("traffic", {})
                    if (config.get("interactive_bytes") != args.interactive_bytes
                            or config.get("udp_priority") != args.guest_udp_priority
                            or bool(config.get("adaptive")) != bool(args.auto_start_kib)
                            or (args.auto_start_kib and config["adaptive"]["min_kib"] != (args.auto_min_kib or 32))
                            or bool((config.get("adaptive") or {}).get("queue_guard")) != args.queue_guard):
                        raise RuntimeError("guest did not accept the requested traffic policy")
                if args.interaction:
                    results["interaction"]["promoted_blocks"] = counters.get("promoted")
                if args.auto_start_kib:
                    trace = []
                    for sample in status["history"]:
                        if sample["room"] and sample["room"]["members"]:
                            stats = sample["room"]["members"][0]["counters"]
                            if stats.get("feedback"):
                                trace.append({"rate_kib": stats["uplink_kib"], **stats["feedback"]})
                    if not trace:
                        raise RuntimeError("no adaptive samples recorded")
                    results["adaptive_samples"] = trace
                if args.uplink_kib and not args.auto_start_kib and counters.get("uplink_kib") != args.uplink_kib:
                    raise RuntimeError("guest did not apply the requested upload budget")
                if path == "mixed" and args.tcp_links and current["link"].get("tcp_links") != args.tcp_links:
                    raise RuntimeError("guest did not use the requested number of TCP/TLS sockets")
                if "udp" in results:
                    results["udp"]["guest_upload_limited"] = counters.get("udp_limited")
                if before != await snapshot():
                    raise RuntimeError("the room member or relay connection changed during measurement")
                return {
                    "path": "quic/tcp-tls" if path == "mixed" else "quic/quic",
                    "load": args.load, "seconds": args.seconds, "warmup_seconds": args.warmup_seconds,
                    "relay_limit_Bps_per_direction": args.limit_kib * 1024,
                    "streams": args.streams if args.load != "udp" else 0,
                    "udp_pps_per_source": args.pps if args.load != "tcp" else 0,
                    "tcp_links_requested": args.tcp_links if path == "mixed" else None,
                    "udp_priority_requested_percent": args.udp_priority,
                    "guest_uplink_KiBps": args.uplink_kib,
                    "guest_traffic": current.get("traffic"),
                    **results,
                }
        finally:
            udp_transport.close()
            for process in reversed(processes):
                if process.returncode is None:
                    try:
                        process.kill()
                    except ProcessLookupError:
                        pass
            await asyncio.gather(*(process.wait() for process in processes))
            if limiter and hasattr(limiter, "udp"):
                await limiter.close()


async def run(args):
    for path in ("quic", "mixed") if args.path == "both" else (args.path,):
        print(json.dumps(await run_path(args, path), separators=(",", ":")), flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin-dir", type=Path, default=Path("target/release"))
    parser.add_argument("--path", choices=("quic", "mixed", "both"), default="both")
    parser.add_argument("--load", choices=("tcp", "udp", "both"), default="both")
    parser.add_argument("--limit-kib", type=int, default=1024, help="relay bytes per second in KiB, per direction")
    parser.add_argument("--seconds", type=int, default=8)
    parser.add_argument("--warmup-seconds", type=int, default=2, help="TCP warm-up before the shared window")
    parser.add_argument("--streams", type=int, default=3, help="concurrent TCP echo streams")
    parser.add_argument("--sources", type=int, default=3, help="UDP source sockets")
    parser.add_argument("--pps", type=int, default=150, help="UDP packets per second per source")
    parser.add_argument("--size", type=int, default=900, help="UDP payload bytes including the probe header")
    parser.add_argument("--tcp-links", type=int, choices=range(1, 5),
                        help="guest TCP/TLS connections for the mixed path")
    parser.add_argument("--lane-kib", type=int, default=0,
                        help="pace each physical TLS socket per direction in KiB/s (mixed only)")
    parser.add_argument("--uplink-kib", type=int, help="pace guest game uploads before transport")
    parser.add_argument("--lane-step-kib", type=int, help="change per-lane rate halfway through measurement")
    parser.add_argument("--interaction", action="store_true", help="add a 20 Hz TCP echo flow of 64-byte messages")
    parser.add_argument("--interactive-bytes", type=int, default=0, help="guest TCP priority threshold")
    parser.add_argument("--auto-start-kib", type=int, help="enable adaptive rate with this starting budget")
    parser.add_argument("--auto-min-kib", type=int, help="minimum adaptive budget per member (default 32)")
    parser.add_argument("--queue-guard", action="store_true", help="enable early congestion response with adaptive pacing")
    parser.add_argument("--queue-target-ms", type=int, default=35)
    parser.add_argument("--guest-udp-priority", type=int, default=60)
    parser.add_argument("--udp-priority", type=int, help="relay UDP priority percentage")
    args = parser.parse_args()
    args.bin_dir = args.bin_dir.resolve()
    if args.lane_kib and (args.path != "mixed" or not 32 <= args.lane_kib <= 65536):
        parser.error("--lane-kib requires --path mixed and 32 to 65536 KiB/s")
    if not (
        1 <= args.limit_kib <= 4194303 and 1 <= args.seconds <= 30
        and 0 <= args.warmup_seconds <= 10 and 1 <= args.streams <= 8
        and 1 <= args.sources <= 8 and 1 <= args.pps <= 1000
        and udp_load.HEADER.size <= args.size <= 8192
        and args.seconds * args.pps * args.sources * args.size <= udp_load.MAX_BYTES
        and (args.uplink_kib is None or 32 <= args.uplink_kib <= 4194303)
        and (args.lane_step_kib is None or (args.lane_kib and 32 <= args.lane_step_kib <= 65536))
        and (args.auto_min_kib is None or (args.auto_start_kib and 32 <= args.auto_min_kib <= args.auto_start_kib))
        and (not args.queue_guard or args.auto_start_kib is not None)
        and (args.auto_start_kib is None or 32 <= args.auto_start_kib <= (args.uplink_kib or 8192))
        and 5 <= args.queue_target_ms <= 500 and 0 <= args.interactive_bytes <= 2048
        and 0 <= args.guest_udp_priority <= 90
        and (args.udp_priority is None or 0 <= args.udp_priority <= 90)
    ):
        parser.error("invalid settings or per-run UDP payload exceeds 64 MiB")
    try:
        asyncio.run(run(args))
    except (OSError, RuntimeError, subprocess.SubprocessError, asyncio.TimeoutError) as error:
        parser.exit(1, f"Benchmark failed: {error or type(error).__name__}\n")


if __name__ == "__main__":
    main()
