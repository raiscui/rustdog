"""Linux roaming acceptance (requires user/net namespaces, iproute2 and OpenSSL).

    python3 tests/manual/iroh_roaming.py target/debug/rdog --bind auto --offline-start --pty
"""

import argparse
import contextlib
import datetime
import json
import os
from pathlib import Path
import pty
import select
import selectors
import socket
import subprocess
import sys
import tempfile
import threading
import time


RELAY_IP = "10.62.0.1"
DAEMON_A = "10.60.0.2"
DAEMON_B = "10.61.0.2"
OPERATOR = "10.64.0.2"
BACKEND = "127.0.0.2"
TARGET = "lab/roaming"


def receipt(event, **fields):
    print(json.dumps(dict(at=datetime.datetime.now(datetime.UTC).isoformat(),
                          event=event, **fields)), flush=True)


def run(*args):
    return subprocess.check_output(args, text=True, stderr=subprocess.STDOUT, timeout=10).strip()


def wait_for(predicate, seconds, label):
    until = time.monotonic() + seconds
    while True:
        result = predicate()
        if result:
            return result
        if time.monotonic() >= until:
            raise AssertionError(label)
        time.sleep(0.10)


def child(stack, *args, **kwargs):
    process = subprocess.Popen(args, **kwargs)

    def stop():
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=4)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait(timeout=4)

    stack.callback(stop)
    return process


def port(addr, transport=socket.SOCK_STREAM):
    with socket.socket(socket.AF_INET, transport) as sock:
        sock.bind((addr, 0))
        return sock.getsockname()[1]


def identity(home, label):
    seed = os.urandom(32)
    private = home / (label + ".key")
    private.write_bytes(seed)
    der = subprocess.run(
        ["openssl", "pkey", "-inform", "DER", "-pubout", "-outform", "DER"],
        input=bytes.fromhex("302e020100300506032b657004220420") + seed,
        capture_output=True, check=True, timeout=5,
    ).stdout
    prefix = bytes.fromhex("302a300506032b6570032100")
    assert der.startswith(prefix) and len(der) == len(prefix) + 32
    return str(private), der.removeprefix(prefix).hex()


class SilentEgress:
    """Byte-transparent TCP gateway; the relay still terminates TLS and authenticates keys."""

    def __init__(self, listener):
        self.listener = listener
        self.state = (0, True)
        self.block_new_sources = set()
        self.blackholed_sources = set()
        self.closed_sources = set()
        self.stopping = threading.Event()
        self.workers = []
        self.acceptor = threading.Thread(target=self.accept, daemon=True)
        self.acceptor.start()

    def set_egress(self, generation, online):
        self.state = (generation, online)

    def accept(self):
        while not self.stopping.is_set():
            try:
                incoming, (source, _) = self.listener.accept()
            except TimeoutError:
                continue
            if source in self.block_new_sources:
                incoming.close()
                receipt("relay_new_tcp_rejected", source=source)
                continue
            generation, _ = self.state
            worker = threading.Thread(target=self.pipe, args=(incoming, source, generation),
                                      daemon=True)
            self.workers.append(worker)
            worker.start()

    def pipe(self, incoming, source, generation):
        daemon = source in (DAEMON_A, DAEMON_B)
        egress = f"127.0.0.{3 + generation}" if daemon else "127.0.0.9"
        with incoming, selectors.DefaultSelector() as sel:
            try:
                with socket.create_connection((BACKEND, self.listener.getsockname()[1]),
                                              timeout=2, source_address=(egress, 0)) as server:
                    if daemon:
                        receipt("relay_tcp_accepted", source=source, egress=egress,
                                peer_port=server.getsockname()[1])
                    sel.register(incoming, selectors.EVENT_READ, server)
                    sel.register(server, selectors.EVENT_READ, incoming)
                    incoming.settimeout(2)
                    while not self.stopping.is_set():
                        if source in self.closed_sources:
                            return
                        for ready, _ in sel.select(0.1):
                            data = ready.fileobj.recv(65536)
                            if not data:
                                return
                            # A NAT reset can erase the old stream without delivering FIN/RST.
                            if source not in self.blackholed_sources and (
                                    not daemon or self.state == (generation, True)):
                                ready.data.sendall(data)
            except (OSError, TimeoutError):
                return

    def close(self):
        self.stopping.set()
        self.acceptor.join()
        for worker in self.workers:
            worker.join()
        self.listener.close()


def main(args, stack):
    binary = str(Path(args.binary).resolve(strict=True))
    rendezvous_binary = str(Path(args.rendezvous_binary or binary).resolve(strict=True))
    os.umask(0o077)
    home = Path(stack.enter_context(tempfile.TemporaryDirectory(prefix="iroh-roaming-")))
    env = dict(PATH="/usr/sbin:/usr/bin:/bin", HOME=str(home), TMPDIR=str(home),
               LANG="C.UTF-8", RDOG_LOG_LEVEL="debug")
    daemon_net = child(stack, "unshare", "-n", "sh", "-c",
                       "echo ready; exec sleep 600", stdout=subprocess.PIPE, text=True)
    assert daemon_net.stdout.readline().strip() == "ready", "cannot create daemon namespace"
    ns = ("nsenter", "-t", str(daemon_net.pid), "-n", "--")
    reader_net = child(stack, "unshare", "-n", "sh", "-c",
                       "echo ready; exec sleep 600", stdout=subprocess.PIPE, text=True)
    assert reader_net.stdout.readline().strip() == "ready", "cannot create reader namespace"
    reader_ns = ("nsenter", "-t", str(reader_net.pid), "-n", "--")
    operator_net = child(stack, "unshare", "-n", "sh", "-c",
                         "echo ready; exec sleep 600", stdout=subprocess.PIPE, text=True)
    assert operator_net.stdout.readline().strip() == "ready", "cannot create operator namespace"
    operator_ns = ("nsenter", "-t", str(operator_net.pid), "-n", "--")
    run("ip", "link", "set", "lo", "up")
    run("ip", "addr", "add", RELAY_IP + "/32", "dev", "lo")
    run(*ns, "ip", "link", "set", "lo", "up")
    run(*reader_ns, "ip", "link", "set", "lo", "up")
    run("ip", "link", "add", "reader-gw", "type", "veth", "peer", "name", "reader-wan")
    run("ip", "link", "set", "reader-wan", "netns", str(reader_net.pid))
    run("ip", "addr", "add", "10.63.0.1/24", "dev", "reader-gw")
    run("ip", "link", "set", "reader-gw", "up")
    run(*reader_ns, "ip", "addr", "add", "10.63.0.2/24", "dev", "reader-wan")
    run(*reader_ns, "ip", "link", "set", "reader-wan", "up")
    run(*reader_ns, "ip", "route", "add", "default", "via", "10.63.0.1")
    run(*operator_ns, "ip", "link", "set", "lo", "up")
    run("ip", "link", "add", "operator-gw", "type", "veth", "peer", "name", "operator-wan")
    run("ip", "link", "set", "operator-wan", "netns", str(operator_net.pid))
    run("ip", "addr", "add", "10.64.0.1/24", "dev", "operator-gw")
    run("ip", "link", "set", "operator-gw", "up")
    run(*operator_ns, "ip", "addr", "add", OPERATOR + "/24", "dev", "operator-wan")
    run(*operator_ns, "ip", "link", "set", "operator-wan", "up")
    run(*operator_ns, "ip", "route", "add", "default", "via", "10.64.0.1")
    for letter, segment in (("a", 60), ("b", 61)):
        run("ip", "link", "add", f"gw{letter}", "type", "veth", "peer", "name", f"wan{letter}")
        run("ip", "link", "set", f"wan{letter}", "netns", str(daemon_net.pid))
        run("ip", "addr", "add", f"10.{segment}.0.1/24", "dev", f"gw{letter}")
        run("ip", "link", "set", f"gw{letter}", "up")

    def network(letter):
        segment = 60 if letter == "a" else 61
        run(*ns, "ip", "addr", "add", f"10.{segment}.0.2/24", "dev", f"wan{letter}")
        run(*ns, "ip", "link", "set", f"wan{letter}", "up")
        run(*ns, "ip", "route", "replace", "default", "via", f"10.{segment}.0.1")
        route = run(*ns, "ip", "route", "get", RELAY_IP)
        assert f"src 10.{segment}.0.2" in route, route
        receipt("route", selected=route)

    if args.overlap == "host-route":
        network("b")
    if not args.offline_start:
        network("a")
    directory_ip = "::1"
    if args.direct_directory_v6:
        directory_ip = "fd62::1"
        run("ip", "-6", "addr", "add", directory_ip + "/128", "dev", "lo", "nodad")
        for prefix, gateway_dev, link_ns, link_dev in (
            ("fd60", "gwa", ns, "wana"), ("fd63", "reader-gw", reader_ns, "reader-wan"),
        ):
            run("ip", "-6", "addr", "add", prefix + "::1/64", "dev", gateway_dev, "nodad")
            run(*link_ns, "ip", "-6", "addr", "add", prefix + "::2/64", "dev", link_dev, "nodad")
            run(*link_ns, "ip", "-6", "route", "add", directory_ip + "/128",
                "via", prefix + "::1", "dev", link_dev)
    daemon_key, daemon_id = identity(home, "daemon")
    directory_key, directory_id = identity(home, "directory")
    reader_key, reader_id = identity(home, "reader")
    operator_key, operator_id = identity(home, "operator")
    cert, tls_key = home / "relay.pem", home / "relay-key.pem"
    subprocess.run(
        ["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
         "-nodes", "-subj", "/CN=localhost", "-addext", f"subjectAltName=IP:{RELAY_IP}",
         "-addext", "basicConstraints=critical,CA:FALSE",
         "-days", "1", "-keyout", tls_key, "-out", cert],
        env=env, capture_output=True, check=True, timeout=5,
    )
    listener = socket.socket()
    listener.bind((RELAY_IP, 0))
    listener.listen()
    listener.settimeout(0.1)
    https = listener.getsockname()[1]
    egress = SilentEgress(listener)
    stack.callback(egress.close)
    url = f"https://{RELAY_IP}:{https}"
    qad = port(RELAY_IP, socket.SOCK_DGRAM)
    directory_relay = dict(url=url, root_cert=str(cert))
    relay = dict(**directory_relay, qad_port=qad)
    if args.direct_directory_v6:
        with socket.socket(socket.AF_INET6, socket.SOCK_DGRAM) as sock:
            sock.bind((directory_ip, 0))
            direct_dir = f"[{directory_ip}]:{sock.getsockname()[1]}"
        directory = dict(id=directory_id, addr=direct_dir)
        directory_url = f"iroh://{direct_dir}"
        directory_flags = dict(bind=direct_dir)
        reader_bind = "[fd63::2]:0"
    else:
        directory = dict(id=directory_id, via_relay=True, relay=directory_relay)
        directory_url = url
        directory_flags = dict(bind=f"127.0.0.1:{port('127.0.0.1', socket.SOCK_DGRAM)}",
                               directory_relay=directory_relay)
        reader_bind = "127.0.0.1:0"

    def profile(label, **values):
        path = home / f"{label}.json"
        path.write_text(json.dumps(values))
        return str(path)

    rdv = profile("directory", key_file=directory_key, routable=True,
                  relay_http=f"{BACKEND}:{port(BACKEND)}", relay_https=f"{BACKEND}:{https}",
                  qad=f"{RELAY_IP}:{qad}", relay_cert=str(cert), relay_key=str(tls_key),
                  advertise=RELAY_IP, registrations={TARGET: daemon_id},
                  lookups=[reader_id, operator_id], **directory_flags)
    policy = home / "policy.json"
    policy.write_text(json.dumps(dict(allow=[reader_id, operator_id], revoked=[])))
    daemon = profile("daemon", key_file=daemon_key, routable=True, directory=directory,
                     name=TARGET, relay=relay, allow=[reader_id],
                     **({"policy_file": str(policy)} if args.pty else {}),
                     **({"bind": args.bind} if args.bind else {}))
    reader = profile("reader", key_file=reader_key, routable=True, directory=directory,
                     relay=relay, bind=reader_bind, path="relay")
    operator = profile("operator", key_file=operator_key, routable=True, directory=directory,
                       relay=relay, bind=reader_bind, path="relay")

    def spawn(label, *command):
        log = home / f"{label}.log"
        output = stack.enter_context(log.open("w"))
        return child(stack, *command, env=env, stdout=output, stderr=output), log

    def ready(proc, log, marker):
        def checked():
            text = log.read_text(errors="replace")
            assert proc.poll() is None, f"exit={proc.returncode}\n{text[-3000:]}"
            return marker in text
        wait_for(checked, 28, f"missing {marker}: {log}")

    def cli(*command):
        return subprocess.run([*reader_ns, binary, *command], env=dict(env, RDOG_LOG_LEVEL="info"),
                              capture_output=True, text=True, timeout=35)

    def peers():
        result = cli("peers", "--directory", directory_url, "--iroh-config", reader, "--json")
        assert result.returncode == 0, result.stderr
        assert args.direct_directory_v6 or "iroh_directory_path=relay" in result.stderr, result.stderr
        entries = json.loads(result.stdout)
        assert all(entry["name"] == TARGET and entry["endpoint_id"] == daemon_id
                   for entry in entries), entries
        return entries

    def ping(number):
        result = cli("control", "--transport", "iroh", "--iroh-config", reader,
                     TARGET, f"@ping#{number}")
        ok = (result.returncode == 0 and '"pong":true' in result.stdout.replace(" ", "")
              and "iroh_path=relay" in result.stderr
              and (args.direct_directory_v6 or "iroh_directory_path=relay" in result.stderr))
        receipt("ping", number=number, ok=ok, path="relay" if ok else None,
                exit=result.returncode, diagnostic=result.stderr.strip() if not ok else None)
        return ok

    def read_pty(master, marker, seconds=12):
        until = time.monotonic() + seconds
        received = b""
        while marker not in received and time.monotonic() < until:
            if select.select([master], [], [], 0.1)[0]:
                try:
                    received += os.read(master, 4096)
                except OSError:
                    break
        return received

    def start_pty():
        master, slave = pty.openpty()
        stack.callback(os.close, master)
        program = ("print('PTY_READY')\nwhile (line := input()) != 'finish':\n"
                   " print('RESULT:' + line)")
        if args.pty_style == "output":
            program = ("import time\nprint('PTY_READY')\nfor i in range(200):\n"
                       " time.sleep(1)\n print(f'OUT:{i:03d}')")
        command = ["setsid", "--ctty", *operator_ns, binary,
                   "control", "--transport", "iroh", "--iroh-config",
                   operator, TARGET, "--pty", "--", "python3", "-u", "-c", program]
        try:
            pty_client = child(stack, *command, env=dict(env, RDOG_LOG_LEVEL="info", TERM="xterm"),
                               stdin=slave, stdout=slave, stderr=slave)
        finally:
            os.close(slave)
        output = read_pty(master, b"PTY_READY")
        assert b"PTY_READY" in output, output.decode(errors="replace")
        return pty_client, master

    def recovered(label, address, budget, number, since=None, directory_source="fd60::2"):
        start = time.monotonic() if since is None else since
        def fresh():
            entries = peers()
            return (entries and entries[0]["candidates"]
                    and all(candidate.startswith(address + ":")
                            for candidate in entries[0]["candidates"]) and entries[0])
        entry = wait_for(fresh, budget, f"{label}: directory still lacks current {address}")
        receipt("directory", stage=label, seconds=round(time.monotonic() - start, 3),
                candidates=entry["candidates"], pid=proc.pid)
        assert ping(number), f"{label}: fresh ping failed"
        assert proc.poll() is None, f"{label}: original daemon {proc.pid} exited"
        if args.bind == "auto":
            sockets = run(*ns, "ss", "-H", "-lunp")
            bound = {line.split()[3] for line in sockets.splitlines() if f"pid={proc.pid}," in line}
            if args.direct_directory_v6:
                prefix = f"[{directory_source}]:"
                assert any(local.startswith(prefix) for local in bound), sockets
                bound = {local for local in bound if not local.startswith(prefix)}
            assert bound and all(local.startswith(address + ":") for local in bound), sockets
            assert set(entry["candidates"]) <= bound, (entry, sockets)
        return entry

    def deny_direct():
        direct = profile("direct", key_file=reader_key, routable=True, directory=directory,
                         relay=relay, bind="10.63.0.2:0", path="direct",
                         direct_connect_timeout_ms=1500)
        result = cli("control", "--transport", "iroh", "--iroh-config", direct, TARGET, "@ping#6")
        assert result.returncode != 0 and "iroh_path=direct unavailable" in result.stderr, result
        assert "iroh_path=relay" not in result.stderr and "pong" not in result.stdout, result
        receipt("direct_refused_without_relay_fallback", exit=result.returncode)

    rdvproc, rdvlog = spawn("relay", rendezvous_binary, "rendezvous", "-c", rdv)
    ready(rdvproc, rdvlog, "iroh rendezvous ready")
    if args.offline_start:
        egress.set_egress(0, False)
    proc, daemon_log = spawn("daemon", *ns, binary, "daemon", "--transport", "iroh", "-c", daemon)
    try:
        if args.offline_start:
            ready(proc, daemon_log, "iroh network waiting for an IPv4 route")
            assert not peers(), "device was registered without an IPv4 route"
            receipt("started_offline", pid=proc.pid)
            network("a")
            ready(proc, daemon_log, "iroh network bound source=" + DAEMON_A)
            time.sleep(8)
            assert proc.poll() is None and not peers(), "device exited or was listed without a relay"
            egress.set_egress(0, True)
            receipt("offline_start_egress_restored", pid=proc.pid)
        ready(proc, daemon_log, "iroh daemon registered")
        if args.direct_directory_v6:
            if args.bind == "auto":
                before = recovered("ipv6_directory_ipv4_data", DAEMON_A, 10, 1)
                run(*ns, "ip", "-6", "addr", "add", "fd60::3/64", "dev", "wana", "nodad")
                run(*ns, "ip", "-6", "addr", "del", "fd60::2/64", "dev", "wana")
                wait_for(lambda: "[fd60::3]:" in run(*ns, "ss", "-H", "-lunp"), 20,
                         "directory socket did not follow the IPv6 source")
                wait_for(lambda: any(entry["generation"] > before["generation"]
                                     for entry in peers()), 10,
                         "registration did not refresh from its new IPv6 source")
                after = recovered("only_ipv6_directory_changed", DAEMON_A, 10, 8,
                                  directory_source="fd60::3")
                assert after["candidates"] == before["candidates"]
            else:
                entries = peers()
                assert entries and any(c.startswith("[fd60::2]:") for c in entries[0]["candidates"])
                assert ping(1)
            return
        recovered("before", DAEMON_A, 10, 1)
        if args.pty:
            pty_client, master = start_pty()
        if args.pty and args.pty_style == "duplex":
            run(*ns, "ip", "route", "replace", "blackhole", RELAY_IP + "/32")
            os.write(master, b"short-outage\n")
            time.sleep(0.70)
            run(*ns, "ip", "route", "del", "blackhole", RELAY_IP + "/32")
            output = read_pty(master, b"RESULT:short-outage")
            assert b"RESULT:short-outage" in output, output.decode(errors="replace")
            assert pty_client.poll() is None, "the original PTY died after a brief interruption"
            assert f"retired source={DAEMON_A}" not in daemon_log.read_text()
            receipt("short_outage_pty_survived", client_pid=pty_client.pid)
        if args.flap:
            run(*ns, "ip", "link", "set", "wana", "down")
            assert DAEMON_A in run(*ns, "ip", "-o", "-4", "addr", "show", "dev", "wana")
            time.sleep(0.70)
            run(*ns, "ip", "link", "set", "wana", "up")
            run(*ns, "ip", "route", "replace", "default", "via", "10.60.0.1")
            route = run(*ns, "ip", "route", "get", RELAY_IP)
            assert f"src {DAEMON_A}" in route, route
            receipt("link_flap_restored", route=route)
            if args.pty:
                os.write(master, b"after-flap\n")
                output = read_pty(master, b"RESULT:after-flap", seconds=12)
                receipt("flap_old_pty", answered=b"RESULT:after-flap" in output,
                        client_exit=pty_client.poll())
            wait_for(lambda: peers(), 30, "directory did not recover from a link flap")
            assert ping(7), "fresh ping never recovered from a link flap"
            assert f"retired source={DAEMON_A}" not in daemon_log.read_text()
            receipt("link_flap_recovered_without_rebinding", pid=proc.pid)
        if args.overlap:
            run(*ns, "ip", "route", "add", "table", "100", "default", "via",
                "10.60.0.1", "dev", "wana")
            run(*ns, "ip", "rule", "add", "from", DAEMON_A, "lookup", "100")
            if args.overlap in ("dead-first", "host-route"):
                run("ip", "route", "replace", "blackhole", DAEMON_A + "/32")
            if args.overlap == "host-route":
                default = run(*ns, "ip", "route", "show", "default")
                run(*ns, "ip", "route", "replace", RELAY_IP + "/32", "via", "10.61.0.1")
                route = run(*ns, "ip", "route", "get", RELAY_IP)
                assert f"src {DAEMON_B}" in route and run(*ns, "ip", "route", "show", "default") == default
                receipt("relay_host_route_changed", default=default, route=route)
            else:
                if args.overlap == "new-tls-blocked":
                    egress.block_new_sources.add(DAEMON_A)
                network("b")
            old_route = run(*ns, "ip", "route", "get", RELAY_IP, "from", DAEMON_A)
            assert "dev wana" in old_route, old_route
            assert DAEMON_A in run(*ns, "ip", "-o", "-4", "addr", "show", "dev", "wana")
            receipt("old_address_retained", source=DAEMON_A, route=old_route)
            if args.overlap == "healthy-first":
                if args.pty:
                    pulse = b"RESULT:overlap-healthy"
                    time.sleep(2)
                    os.write(master, b"overlap-healthy\n")
                    output = read_pty(master, pulse)
                    receipt("old_pty_after_route_preference_change", answered=pulse in output,
                            client_exit=pty_client.poll())
                current = peers()
                receipt("healthy_overlap_list", candidates=current[0]["candidates"] if current else [])
                assert current and all(c.startswith(DAEMON_A + ":")
                                       for c in current[0]["candidates"]), current
                if args.pty:
                    assert pulse in output and pty_client.poll() is None
                run("ip", "route", "replace", "blackhole", DAEMON_A + "/32")
            elif args.overlap == "new-tls-blocked":
                assert args.pty, "--pty is required for the existing-flow control"
                probe = subprocess.run(
                    [*ns, "openssl", "s_client", "-bind", f"{DAEMON_A}:0",
                     "-connect", f"{RELAY_IP}:{https}", "-CAfile", str(cert),
                     "-verify_ip", RELAY_IP, "-verify_return_error"],
                    stdin=subprocess.DEVNULL, capture_output=True, timeout=6,
                )
                assert probe.returncode != 0, "new TLS from A was not blocked"
                started = time.monotonic()
                if args.pty_style == "output":
                    # Require output after the old absolute grace even with no local stdin.
                    final = b"OUT:043"
                    output = read_pty(master, final, 50)
                    assert final in output and pty_client.poll() is None, output
                elif args.pty_style == "silent":
                    time.sleep(40)
                    assert pty_client.poll() is None, "silent live PTY was closed"
                    os.write(master, b"after-silence\n")
                    assert b"RESULT:after-silence" in read_pty(master, b"RESULT:after-silence", 4)
                else:
                    index = 0
                    while time.monotonic() - started < 40:
                        message = f"still-live-{index}".encode()
                        os.write(master, message + b"\n")
                        answer = b"RESULT:" + message
                        output = read_pty(master, answer, 3)
                        assert answer in output and pty_client.poll() is None, output
                        receipt("existing_pty_roundtrip", index=index, pid=pty_client.pid)
                        index += 1
                        time.sleep(1)
                assert f"retired source={DAEMON_A}" not in daemon_log.read_text()
                receipt("existing_pty_survived", style=args.pty_style, client_pid=pty_client.pid,
                        seconds=round(time.monotonic() - started, 3))
                assert ping(7), "new relay ping failed while leaving the original PTY intact"
                if args.migrated_relay:
                    egress.closed_sources.add(DAEMON_A)
                    time.sleep(0.3)
                    run("ip", "route", "replace", "blackhole", DAEMON_A + "/32")
                    receipt("old_uplink_blackholed", source=DAEMON_A)
                    wait_for(lambda: ping(8), 35, "relay did not rejoin from the new source")
                    os.write(master, b"through-replacement-relay\n")
                    marker = b"RESULT:through-replacement-relay"
                    assert marker in read_pty(master, marker, 6)
                    current = peers()
                    assert current and all(c.startswith(DAEMON_A + ":")
                                           for c in current[0]["candidates"]), current
                    receipt("existing_pty_migrated_but_udp_bind_retained", client_pid=pty_client.pid,
                            candidates=current[0]["candidates"])
                if args.natural_finish:
                    os.write(master, b"finish\n")
                    assert pty_client.wait(timeout=10) == 0, "old PTY did not finish normally"
                    receipt("existing_pty_finished_normally", client_pid=pty_client.pid)
                else:
                    run("ip", "route", "replace", "blackhole", DAEMON_A + "/32")
            if not args.natural_finish:
                assert "blackhole" in run("ip", "route", "show", DAEMON_A + "/32")
                if args.pty:
                    egress.blackholed_sources.add(OPERATOR)
                receipt("old_uplink_blackholed", source=DAEMON_A)
        else:
            run(*ns, "ip", "addr", "flush", "dev", "wana")
            run(*ns, "ip", "link", "set", "wana", "down")
            assert "wana" not in run(*ns, "ip", "route", "show", "default")
            assert not run(*ns, "ip", "-o", "-4", "addr", "show", "dev", "wana")
            receipt("old_address_removed", source=DAEMON_A)
            network("b")
        entry = recovered("new_address", DAEMON_B, args.recovery_budget, 2)
        if args.pty and not args.natural_finish:
            wait_for(lambda: "iroh_lane_closed" in daemon_log.read_text(), 5,
                     "replacement did not close the old server lane")
            if args.overlap == "new-tls-blocked":
                matching = [line for line in daemon_log.read_text().splitlines()
                            if "iroh_lane_closed" in line]
                assert matching and all("reason=TimedOut" in line for line in matching), matching
            receipt("fixed_socket_replacement_closed_old_pty_lane", client_exit=pty_client.poll(),
                    client_pid=pty_client.pid)

        if args.handoff_only:
            return
        generation_route = run(*ns, "ip", "route", "get", RELAY_IP)
        outage = time.monotonic()
        egress.set_egress(1, False)
        receipt("silent_blackhole", route=generation_route)
        wait_for(lambda: not peers(), 25, "directory continued to list an expired daemon")
        receipt("lease_expired", pid=proc.pid)
        assert not ping(3), "ping reached an absent directory entry"
        time.sleep(max(0, 17 - (time.monotonic() - outage)))
        start = time.monotonic()
        egress.set_egress(1, True)
        assert run(*ns, "ip", "route", "get", RELAY_IP) == generation_route
        receipt("silent_egress_restored", route=generation_route)
        restored = recovered("same_address_new_egress", DAEMON_B, args.recovery_budget, 4, start)
        assert restored["candidates"] == entry["candidates"], (entry, restored)
        if args.bind == "auto":
            assert restored["generation"] > entry["generation"], (entry, restored)
        time.sleep(16)
        renewed = recovered("renewed_again", DAEMON_B, 2, 5)
        if args.pty:
            assert daemon_log.read_text().count("iroh pty opened session=") == 1
            receipt("old_pty_client_after_handoff", exit=pty_client.poll(), client_pid=pty_client.pid)
        if args.bind == "auto":
            assert renewed["generation"] > restored["generation"], (restored, renewed)
            deny_direct()
            proc.terminate()
            assert proc.wait(timeout=7) == 0, "auto daemon did not shut down cleanly"
            receipt("daemon_shutdown", pid=proc.pid, exit=proc.returncode)
            wrong_owner = profile("wrong-owner", key_file=operator_key, routable=True,
                                  directory=directory, name=TARGET, relay=relay,
                                  allow=[reader_id], bind="auto")
            denied, denied_log = spawn("wrong-owner", *ns, binary, "daemon",
                                       "--transport", "iroh", "-c", wrong_owner)
            assert denied.wait(timeout=20) != 0 and "iroh_registration_denied" in denied_log.read_text()
            assert "iroh daemon registered" not in denied_log.read_text()
            receipt("wrong_owner_refused", exit=denied.returncode)
            unknown_key, _ = identity(home, "unadmitted")
            unadmitted = profile("unadmitted", key_file=unknown_key, routable=True,
                                 directory=directory, name=TARGET, relay=relay,
                                 allow=[reader_id], bind="auto")
            denied, denied_log = spawn("unadmitted", *ns, binary, "daemon",
                                       "--transport", "iroh", "-c", unadmitted)
            assert denied.wait(timeout=20) != 0 and "iroh relay authentication denied" in denied_log.read_text()
            assert "iroh daemon registered" not in denied_log.read_text()
            receipt("unadmitted_relay_key_refused", exit=denied.returncode)
    finally:
        for log in (rdvlog, daemon_log):
            for line in log.read_text(errors="replace").splitlines():
                if any(text in line for text in ("iroh directory registered", "iroh daemon registered",
                           "iroh directory renewal failed", "link change detected",
                           "iroh network", "iroh pty opened", "iroh_lane_closed",
                           "iroh control connection failed")):
                    receipt("product_log", role=log.stem, line=line)


if __name__ == "__main__":
    if "RDOG_ROAMING_TEST_NETNS" not in os.environ:
        os.environ["RDOG_ROAMING_TEST_NETNS"] = "1"
        os.execvp("unshare", ["unshare", "-Urn", sys.executable, __file__, *sys.argv[1:]])
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary")
    parser.add_argument("--bind", help="daemon bind field (omitted uses the existing wildcard)")
    parser.add_argument("--rendezvous-binary", help="optional older relay/directory binary")
    parser.add_argument("--offline-start", action="store_true")
    parser.add_argument("--pty", action="store_true")
    parser.add_argument("--pty-style", choices=("duplex", "output", "silent"), default="duplex")
    parser.add_argument("--natural-finish", action="store_true")
    parser.add_argument("--migrated-relay", action="store_true")
    parser.add_argument("--flap", action="store_true")
    parser.add_argument("--overlap", choices=("healthy-first", "dead-first", "host-route",
                                               "new-tls-blocked"))
    parser.add_argument("--direct-directory-v6", action="store_true")
    parser.add_argument("--handoff-only", action="store_true")
    parser.add_argument("--recovery-budget", type=float, default=30)
    with contextlib.ExitStack() as resources:
        args = parser.parse_args()
        if args.migrated_relay and not (args.overlap == "new-tls-blocked"
                                        and args.pty and args.pty_style == "duplex"
                                        and args.natural_finish):
            parser.error("--migrated-relay requires --overlap new-tls-blocked --pty --natural-finish")
        main(args, resources)
