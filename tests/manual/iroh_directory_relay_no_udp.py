"""RAI-1795: prove TLS relay transport works when the macOS client cannot send UDP.

Run: python3 tests/manual/iroh_directory_relay_no_udp.py target/debug/rdog
Requires macOS sandbox-exec and OpenSSL with Ed25519 support on PATH.
"""

import json
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from contextlib import ExitStack
from pathlib import Path

LOOPBACK = "127.0.0.1"
TARGET = "lab/no-udp"
UDP_PROBE = """
import errno, socket, sys

family, host, port, blocked = sys.argv[1:]
with socket.socket(int(family), socket.SOCK_DGRAM) as sender:
    try:
        sent = sender.sendto(b"iroh-udp-control", (host, int(port)))
    except OSError as error:
        if blocked != "1" or error.errno not in (errno.EPERM, errno.EACCES):
            raise
    else:
        if blocked == "1" or sent != len(b"iroh-udp-control"):
            raise SystemExit("unexpected UDP send result")
"""


def identity(home, openssl, label, env):
    seed = os.urandom(32)
    private = home / f"{label}.key"
    private.write_bytes(seed)
    prefix = bytes.fromhex("302e020100300506032b657004220420")
    public_prefix = bytes.fromhex("302a300506032b6570032100")
    public = subprocess.run(
        [openssl, "pkey", "-inform", "DER", "-pubout", "-outform", "DER"],
        input=prefix + seed, capture_output=True, check=True, timeout=5, env=env,
    ).stdout
    assert public.startswith(public_prefix) and len(public) == len(public_prefix) + 32
    return str(private), public.removeprefix(public_prefix).hex()


def free_ports():
    with ExitStack() as stack:
        ports = []
        for kind in (socket.SOCK_DGRAM, socket.SOCK_STREAM, socket.SOCK_STREAM, socket.SOCK_DGRAM):
            listener = stack.enter_context(socket.socket(socket.AF_INET, kind))
            listener.bind((LOOPBACK, 0))
            ports.append(listener.getsockname()[1])
        return ports


def stop(child):
    if child.poll() is None:
        child.terminate()
        try:
            child.wait(timeout=5)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait(timeout=5)


def ready(child, logfile, marker):
    until = time.monotonic() + 30
    while time.monotonic() < until:
        assert child.poll() is None, f"{logfile.stem} exited before ready: {child.returncode}"
        if any(marker in line for line in logfile.read_text().splitlines(keepends=True)
               if line.endswith("\n")):
            return
        time.sleep(0.04)
    raise AssertionError(f"{logfile.stem} did not become ready")


def udp_delivery_check(run_client):
    for family, host in ((socket.AF_INET, LOOPBACK), (socket.AF_INET6, "::1")):
        with socket.socket(family, socket.SOCK_DGRAM) as listener:
            listener.bind((host, 0))
            listener.settimeout(1)
            command = [sys.executable, "-c", UDP_PROBE, str(int(family)), host,
                       str(listener.getsockname()[1])]
            assert run_client([*command, "0"], blocked=False).returncode == 0, "UDP control send failed"
            assert listener.recv(64) == b"iroh-udp-control", "UDP control was not delivered"
            assert run_client([*command, "1"]).returncode == 0, "sandbox did not deny UDP send"
            listener.settimeout(0.25)
            try:
                listener.recv(64)
            except TimeoutError:
                pass
            else:
                raise AssertionError("sandboxed UDP was delivered")
            print(f"{family.name} UDP: unsandboxed delivered; sandboxed denied and not delivered")


def check_pong(result, request_id):
    assert result.returncode == 0, f"ping {request_id} exited {result.returncode}"
    responses = [json.loads(line.removeprefix("@response "))
                 for line in result.stdout.splitlines() if line.startswith("@response ")]
    assert len(responses) == 1 and responses[0]["id"] == request_id, "missing matching response"
    assert responses[0]["value"]["pong"] is True, "response is not a pong"


def paths(result):
    return re.findall(r"\biroh_path=(direct|relay|unknown)\s*$", result.stderr, re.MULTILINE)


def main(binary, openssl, home):
    env = dict(PATH="/usr/bin:/bin", HOME=str(home), TMPDIR=str(home), LANG="C.UTF-8")
    rendezvous_key, rendezvous_id = identity(home, openssl, "rendezvous", env)
    daemon_key, daemon_id = identity(home, openssl, "daemon", env)
    allowed_key, allowed_id = identity(home, openssl, "allowed", env)
    denied_key, denied_id = identity(home, openssl, "denied", env)
    cert, key = home / "relay.pem", home / "relay-key.pem"
    subprocess.run(
        [openssl, "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
         "-nodes", "-subj", "/CN=localhost", "-addext", f"subjectAltName=IP:{LOOPBACK}",
         "-addext", "basicConstraints=critical,CA:FALSE", "-days", "1",
         "-keyout", key, "-out", cert],
        env=env, capture_output=True, check=True, timeout=5, cwd=home,
    )
    directory, http, https, qad = free_ports()

    def addr(port):
        return f"{LOOPBACK}:{port}"

    def config(label, **values):
        path = home / f"{label}.json"
        path.write_text(json.dumps(values))
        return str(path)

    relay = dict(url=f"https://{addr(https)}", qad_port=qad, root_cert=str(cert))
    directory_relay = dict(url=relay["url"], root_cert=str(cert))
    via_relay = dict(id=rendezvous_id, via_relay=True, relay=directory_relay)
    rendezvous = config("rendezvous", key_file=rendezvous_key, bind=addr(directory),
                        relay_http=addr(http), relay_https=addr(https), qad=addr(qad),
                        relay_cert=str(cert), relay_key=str(key), registrations={TARGET: daemon_id},
                        lookups=[allowed_id, denied_id], directory_relay=directory_relay)
    daemon = config("daemon", key_file=daemon_key, directory=via_relay, relay=relay,
                    name=TARGET, allow=[allowed_id])
    direct = config("direct", key_file=allowed_key, directory=via_relay, relay=relay, path="direct")
    auto = config("auto", key_file=allowed_key, directory=via_relay, relay=relay, path="auto")
    denied = config("denied", key_file=denied_key, directory=via_relay, relay=relay, path="auto")
    sandbox = [
        "/usr/bin/sandbox-exec", "-p",
        '(version 1) (allow default) (deny network-outbound (remote udp) (remote tcp)) '
        f'(allow network-outbound (remote tcp "localhost:{https}"))',
    ]

    def run_client(command, blocked=True):
        with tempfile.TemporaryDirectory(prefix="client-", dir=home) as client_home:
            return subprocess.run(
                (sandbox if blocked else []) + command, cwd=client_home,
                env=dict(env, HOME=client_home, TMPDIR=client_home), stdin=subprocess.DEVNULL,
                capture_output=True, text=True, timeout=45,
            )

    def ping(profile, request_id, blocked=True):
        return run_client([binary, "control", "--transport", "iroh", "--iroh-config", profile,
                           TARGET, f"@ping#{request_id}"], blocked)

    def start(stack, name, args, marker):
        logfile = home / f"{name}.log"
        with logfile.open("w") as output:
            child = subprocess.Popen([binary, *args], cwd=home, env=env, stdin=subprocess.DEVNULL,
                                     stdout=output, stderr=subprocess.STDOUT)
        stack.callback(stop, child)
        ready(child, logfile, marker)
        return logfile

    udp_delivery_check(run_client)
    with ExitStack() as stack:
        start(stack, "rendezvous", ["rendezvous", "-c", rendezvous], "iroh rendezvous ready")
        daemon_log = start(stack, "daemon", ["daemon", "--transport", "iroh", "-c", daemon],
                           "iroh daemon registered")
        baseline = ping(direct, 40, blocked=False)
        check_pong(baseline, 40)
        assert paths(baseline) == ["direct"], "baseline was not direct"
        print("CLI baseline: explicit direct exit=0; pong=true; path=direct")

        failed = ping(direct, 41)
        assert failed.returncode > 0 and not failed.stdout, "sandboxed explicit direct did not fail closed"
        assert "iroh_directory_path=relay" in failed.stderr, "explicit direct failed before lookup"
        assert "iroh_path=direct unavailable" in failed.stderr and not paths(failed), \
            "explicit direct did not fail at the data dial"
        print(f"CLI explicit direct: exit={failed.returncode}; directory=relay; no pong")

        listed = run_client([binary, "peers", "--directory", relay["url"],
                             "--iroh-config", auto, "--json"])
        assert listed.returncode == 0, f"peers exited {listed.returncode}"
        assert "iroh_directory_path=relay" in listed.stderr, "List did not report an actual relay hop"
        entries = json.loads(listed.stdout)
        assert len(entries) == 1 and entries[0]["name"] == TARGET, "registered daemon missing"
        assert entries[0]["endpoint_id"] == daemon_id, "unexpected registered identity"
        assert entries[0]["candidates"] and entries[0]["lease_remaining_ms"] > 0, "missing live lease"
        print("CLI via_relay List: exit=0; directory=relay; one registered daemon with a live lease")

        combined = run_client([binary, "peers", "--all", "--iroh-config", auto,
                               "--subnet", "127.0.0.1/32", "--json"])
        assert combined.returncode == 1, "blocked LAN discovery should report partial failure"
        view = json.loads(combined.stdout)
        assert list(view["errors"]) == ["lan"], view["errors"]
        assert len(view["peers"]) == 1 and view["peers"][0]["sources"] == ["directory"]
        assert view["peers"][0]["directory"]["endpoint_id"] == daemon_id
        print("CLI combined view: LAN failed, authorized directory identity retained")

        answered = ping(auto, 42)
        check_pong(answered, 42)
        assert "iroh_path=direct unavailable" in answered.stderr and paths(answered) == ["relay"], \
            "auto did not fall back to a relay data path"
        assert "iroh ping dispatch path=relay id=42" in daemon_log.read_text(), \
            "daemon did not dispatch the allowed ping over relay"
        print("CLI allowed auto: exit=0; pong=true; client and daemon path=relay")

        refused = ping(denied, 43)
        assert refused.returncode > 0 and not refused.stdout, "denied client got a response"
        assert "iroh_target_denied" in refused.stderr and paths(refused) == ["relay"], \
            "denied client was not rejected by target admission over relay"
        log = daemon_log.read_text()
        assert "iroh admission deny path=relay handler_entries=0" in log, "missing daemon denial"
        assert not re.search(r"iroh ping dispatch path=\S+ id=43\b", log), \
            "denied request reached the ping handler"
        print(f"CLI denied auto: exit={refused.returncode}; iroh_target_denied; no pong or handler entry")


if __name__ == "__main__":
    if sys.platform != "darwin" or not __debug__ or len(sys.argv) != 2:
        raise SystemExit("Run on macOS without Python optimization: " + __doc__)
    openssl = shutil.which("openssl")
    if not openssl:
        raise SystemExit("OpenSSL with Ed25519 support must be on PATH")
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="iroh-no-udp-") as dirname:
        main(str(Path(sys.argv[1]).resolve(strict=True)), openssl, Path(dirname).resolve())
    print("cleanup: owned subprocesses reaped and fixture material removed")
