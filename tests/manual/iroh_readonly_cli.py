import errno
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

binary = str(Path(sys.argv[1]).resolve(strict=True))
scratch = Path(sys.argv[2]).resolve(strict=True)
openssl = shutil.which("openssl")
if not openssl:
    raise SystemExit("OpenSSL with Ed25519 support must be on PATH")
os.umask(0o077)


def identity(home, label):
    seed = os.urandom(32)
    private = home / (label + ".key")
    private.write_bytes(seed)
    private_prefix = bytes.fromhex("302e020100300506032b657004220420")
    public_prefix = bytes.fromhex("302a300506032b6570032100")
    result = subprocess.run(
        [openssl, "pkey", "-inform", "DER", "-pubout", "-outform", "DER"],
        input=private_prefix + seed, capture_output=True, check=True, timeout=5,
    ).stdout
    assert result.startswith(public_prefix) and len(result) == len(public_prefix) + 32
    return str(private), result.removeprefix(public_prefix).hex()


def ready(process, logfile, marker):
    until = time.monotonic() + 12
    while time.monotonic() < until:
        text = logfile.read_text(errors="replace")
        if process.poll() is not None:
            raise RuntimeError(f"{marker}: process exited {process.returncode}: {text[-1800:]}")
        if marker in text:
            return
        time.sleep(0.04)
    raise RuntimeError(f"{marker}: timed out: {text[-1800:]}")


def run(binary_args, **kwargs):
    return subprocess.run([binary, *binary_args], **kwargs)


with tempfile.TemporaryDirectory(prefix="iroh-cli-", dir=scratch) as dirname:
    home = Path(dirname)
    env = dict(PATH="/usr/bin:/bin", HOME=dirname, TMPDIR=dirname, LANG="C.UTF-8")
    rendezvous_key, rendezvous_id = identity(home, "rendezvous")
    daemon_key, daemon_id = identity(home, "daemon")
    second_key, second_id = identity(home, "second")
    allowed_key, allowed_id = identity(home, "allowed")
    denied_key, denied_id = identity(home, "denied")
    cert, key = home / "relay.pem", home / "relay-key.pem"
    subprocess.run(
        [openssl, "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
         "-nodes", "-subj", "/CN=localhost", "-addext", "subjectAltName=IP:127.0.0.1",
         "-addext", "basicConstraints=critical,CA:FALSE",
         "-days", "1", "-keyout", key, "-out", cert],
        env=env, capture_output=True, check=True, timeout=5,
    )
    sockets = [socket.socket(socket.AF_INET, kind) for kind in
               [socket.SOCK_DGRAM, socket.SOCK_STREAM, socket.SOCK_STREAM, socket.SOCK_DGRAM]]
    for sock in sockets:
        sock.bind(("127.0.0.1", 0))
    directory, http, https, qad = [sock.getsockname()[1] for sock in sockets]
    for sock in sockets:
        sock.close()

    target = "lab/readonly"
    second_target = "lab/second"
    addr = lambda port: f"127.0.0.1:{port}"
    directory_config = dict(id=rendezvous_id, addr=addr(directory))
    relay = dict(url=f"https://{addr(https)}", qad_port=qad, root_cert=str(cert))
    directory_relay = dict(url=relay["url"], root_cert=str(cert))
    directory_via_relay = dict(id=rendezvous_id, via_relay=True, relay=directory_relay)

    def config(label, **values):
        result = str(home / f"{label}.json")
        Path(result).write_text(json.dumps(values))
        return result

    rendezvous = config("rendezvous", key_file=rendezvous_key, bind=addr(directory),
                        relay_http=addr(http), relay_https=addr(https), qad=addr(qad),
                        relay_cert=str(cert), relay_key=str(key),
                        registrations={target: daemon_id, second_target: second_id},
                        lookups=[allowed_id, denied_id], directory_relay=directory_relay)
    daemon = config("daemon", key_file=daemon_key, directory=directory_config, relay=relay,
                    name=target, allow=[allowed_id])
    second = config("second", key_file=second_key, directory=directory_config, relay=relay,
                    name=second_target, allow=[allowed_id])
    processes = []

    def start(name, flags, marker):
        logfile = home / f"{name}.log"
        with logfile.open("w") as output:
            child = subprocess.Popen([binary, *flags], cwd=home, env=env, stdin=subprocess.DEVNULL,
                                     stdout=output, stderr=subprocess.STDOUT, start_new_session=True)
        processes.append(child)
        ready(child, logfile, marker)
        print(f"{name}: ready", flush=True)
        return logfile

    def ping(path, key_path, passes):
        client = config("client", key_file=key_path, directory=directory_config,
                        relay=relay, path=path)
        command = ["control", "--transport", "iroh", "--iroh-config", client, target, "@ping#42"]
        result = run(command, cwd=home, env=env, capture_output=True, text=True, timeout=15)
        combined = result.stdout + result.stderr
        if passes:
            responses = [json.loads(line.removeprefix("@response "))
                         for line in result.stdout.splitlines() if line.startswith("@response ")]
            assert result.returncode == 0, combined
            assert len(responses) == 1 and responses[0]["id"] == 42, combined
            assert responses[0]["value"]["pong"] is True, combined
        else:
            assert result.returncode != 0 and "iroh_target_denied" in combined, combined
            assert "@response" not in result.stdout and '"pong":true' not in result.stdout, combined
        assert f"iroh_path={path}" in combined, combined
        outcome = "allowed id=42 pong=true" if passes else "iroh_target_denied; no pong"
        print(f"client iroh_path={path}: {outcome}; exit={result.returncode}")

    def peers(path="direct", key_path=allowed_key, probe=False, via_relay=True, as_json=True):
        client = config("peers", key_file=key_path,
                        directory=directory_via_relay if via_relay else directory_config,
                        relay=relay, path=path)
        url = relay["url"] if via_relay else f"iroh://{addr(directory)}"
        flags = (["--json"] if as_json else []) + (["--probe"] if probe else [])
        return run(["peers", "--directory", url, "--iroh-config", client, *flags],
                   cwd=home, env=env, capture_output=True, text=True, timeout=45)

    def listing(result):
        assert result.returncode == 0, result
        return json.loads(result.stdout)

    def cache_cli(*flags, key_path=allowed_key, via_relay=True,
                  profile_directory=None, url=None, as_json=True, run_env=env):
        if profile_directory is None:
            profile_directory = directory_via_relay if via_relay else directory_config
        if url is None:
            url = relay["url"] if via_relay else f"iroh://{addr(directory)}"
        client = config("peers-cache", key_file=key_path, directory=profile_directory,
                        relay=relay, path="direct")
        return run(["peers", "--directory", url, "--iroh-config", client, *flags,
                    *(["--json"] if as_json else [])],
                   cwd=home, env=run_env, capture_output=True, text=True, timeout=4)

    def cache_error(result, reason):
        assert result.returncode != 0 and reason in result.stderr and not result.stdout, result

    def cached_listing(**kwargs):
        result = cache_cli("--cached", **kwargs)
        cached = listing(result)
        assert cached["source"] == "directory_cached" and cached["observed_at_unix_ms"] > 0, cached
        assert "iroh_directory_path" not in result.stderr, result
        return cached

    cache_dir = home / ".rdog" / "iroh-peers"
    try:
        cache_error(run(["peers", "--cached"], cwd=home, env=env,
                        capture_output=True, text=True, timeout=4), "--iroh-config")
        start("rendezvous", ["rendezvous", "-c", rendezvous],
              f"iroh rendezvous ready relay_https={addr(https)} advertised={addr(https)} qad={addr(qad)}")
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
            try:
                probe.bind(("127.0.0.1", qad))
            except OSError as error:
                assert error.errno == errno.EADDRINUSE, error
            else:
                raise AssertionError("rendezvous did not bind its QAD UDP port")
        print("rendezvous: embedded HTTPS relay ready; QAD UDP bind confirmed")
        assert listing(peers()) == []
        empty = cached_listing()
        assert empty["peers"] == [], empty
        (relay_snapshot,) = cache_dir.glob("*.json")
        assert relay_snapshot.stat().st_mode & 0o077 == 0
        assert cache_dir.stat().st_mode & 0o077 == 0
        cache_error(cache_cli("--cached", "--probe"), "--probe")
        blocked_home = home / "non-directory-home"
        blocked_home.touch()
        assert listing(cache_cli(via_relay=False, run_env=dict(env, HOME=str(blocked_home)))) == []
        denied = peers(key_path=daemon_key)
        assert denied.returncode != 0 and "iroh_lookup_denied" in denied.stderr, denied
        assert not denied.stdout, denied
        cache_error(cache_cli("--cached", key_path=daemon_key), "iroh_peers_cache_missing")
        print("peers: empty array and registration owner denied without reader membership")
        daemon_log = start("daemon", ["daemon", "--transport", "iroh", "-c", daemon],
                           "iroh daemon registered")
        second_log = start("second", ["daemon", "--transport", "iroh", "-c", second],
                           "iroh daemon registered")
        relayed = peers()
        entries = listing(relayed)
        assert "iroh_directory_path=relay" in relayed.stderr, relayed
        assert [entry["name"] for entry in entries] == [target, second_target], entries
        assert [entry["name"] for entry in listing(peers(via_relay=False))] == [target, second_target]
        (direct_snapshot,) = set(cache_dir.glob("*.json")) - {relay_snapshot}
        for entry, endpoint in zip(entries, [daemon_id, second_id]):
            assert entry["endpoint_id"] == endpoint and entry["relay"].rstrip("/") == relay["url"], entry
            assert entry["candidates"] and entry["lease_remaining_ms"] > 0, entry
            assert "generation" in entry and "probe" not in entry, entry
        table = peers(as_json=False)
        assert table.returncode == 0 and "REGISTERED AGE" in table.stdout, table
        assert target in table.stdout and second_target in table.stdout, table
        assert daemon_id[:10] in table.stdout and daemon_id not in table.stdout, table
        print("peers: one HTTPS-relay directory call listed both daemons")
        for path in ("direct", "relay"):
            for entry, log in zip(listing(peers(path=path, probe=True)), [daemon_log, second_log]):
                observation = entry["probe"]
                assert observation["path"] == path and observation["rtt_ms"] > 0, entry
                assert log.read_text().count(f"iroh ping dispatch path={path} id=1") == 1, entry
                print(f"peers: {entry['name']} {path} rtt_ms={observation['rtt_ms']:.3f}")
        assert all("probe" not in row for row in cached_listing()["peers"])
        for path in ("direct", "relay"):
            ping(path, allowed_key, True)
            ping(path, denied_key, False)
            text = daemon_log.read_text()
            assert text.count(f"iroh admission deny path={path} handler_entries=0") == 1, text
            assert text.count(f"iroh ping dispatch path={path} id=42") == 1, text
            print(f"daemon: iroh ping dispatch path={path} id=42")
            print(f"daemon: iroh admission deny path={path} handler_entries=0")
        unknown = listing(peers(key_path=denied_key, probe=True))
        assert len(unknown) == 2, unknown
        for entry in unknown:
            assert entry["probe"] == dict(path="unknown", rtt_ms=None, error="iroh_target_denied"), entry
        print("peers: reader without target permission has unknown path and no RTT")
        client = config("client", key_file=allowed_key, directory=directory_config,
                        relay=relay, path="direct")
        for name, line, reason in (
            ("lab/not_registered", "@ping#42", "iroh_target_not_registered"),
            (target, "@capabilities", "iroh_readonly_ping_required"),
        ):
            result = run(["control", "--transport", "iroh", "--iroh-config", client, name, line],
                         cwd=home, env=env, capture_output=True, text=True, timeout=15)
            assert result.returncode != 0 and reason in result.stderr and not result.stdout, result
            print(f"client: {reason}; exit={result.returncode}")
        ping("direct", allowed_key, True)
        assert all(child.poll() is None for child in processes)
        print("renegotiated direct session reached the original running daemon")
        live = listing(peers())
        assert [entry["name"] for entry in live] == [target, second_target], live
        assert listing(peers(via_relay=False))
        cert_copy = home / "same-root.pem"
        cert_copy.write_bytes(cert.read_bytes())
        other_cert = home / "other-root.pem"
        subprocess.run([openssl, "req", "-x509", "-key", key, "-subj", "/CN=other",
                        "-days", "1", "-out", other_cert], env=env,
                       capture_output=True, check=True, timeout=5)
        for child in processes[1:]:
            child.terminate()
        processes[0].terminate()
        processes[0].wait(timeout=5)
        for child in processes[1:]:
            child.wait(timeout=5)
        cached = cached_listing(url=relay["url"] + "/")
        assert [entry["name"] for entry in cached["peers"]] == [target, second_target], cached
        for row, current in zip(cached["peers"], live):
            assert 0 < row["lease_remaining_ms"] < current["lease_remaining_ms"], (row, current)
            assert row["endpoint_id"] == current["endpoint_id"] and "probe" not in row, row
        table = cache_cli("--cached", as_json=False)
        assert table.returncode == 0 and "directory_cached" in table.stdout, table
        assert str(cached["observed_at_unix_ms"]) in table.stdout and target in table.stdout, table
        cache_error(cache_cli("--cached", profile_directory=dict(directory_via_relay, id=second_id)),
                    "iroh_peers_cache_missing")
        copied_root = dict(directory_via_relay, relay=dict(directory_relay, root_cert=str(cert_copy)))
        same_trust = cached_listing(profile_directory=copied_root)
        assert same_trust["observed_at_unix_ms"] == cached["observed_at_unix_ms"], same_trust
        changed_root = dict(directory_via_relay, relay=dict(directory_relay, root_cert=str(other_cert)))
        cache_error(cache_cli("--cached", profile_directory=changed_root), "iroh_peers_cache_missing")
        assert cached_listing(via_relay=False)["peers"]
        cache_error(cache_cli("--cached", key_path=allowed_key, via_relay=False,
                              profile_directory=dict(directory_config, addr=addr(qad)),
                              url=f"iroh://{addr(qad)}"), "iroh_peers_cache_missing")
        saved_snapshot = relay_snapshot.read_text()
        snapshot = json.loads(saved_snapshot)
        snapshot["entries"][0]["lease_remaining_ms"] = 1
        relay_snapshot.write_text(json.dumps(snapshot))
        assert [row["name"] for row in cached_listing()["peers"]] == [second_target]
        snapshot["entries"][1]["lease_remaining_ms"] = 1
        relay_snapshot.write_text(json.dumps(snapshot))
        cache_error(cache_cli("--cached"), "iroh_peers_cache_expired")
        snapshot["observed_at_unix_ms"] = time.time_ns() // 1_000_000 + 60_000
        relay_snapshot.write_text(json.dumps(snapshot))
        cache_error(cache_cli("--cached"), "iroh_peers_cache_future")
        relay_snapshot.write_text("{")
        cache_error(cache_cli("--cached"), "iroh_peers_cache_corrupt")
        relay_snapshot.write_text(saved_snapshot)
        assert cached_listing()["observed_at_unix_ms"] == cached["observed_at_unix_ms"]
        assert relay_snapshot.read_text() == saved_snapshot
        print("peers: cached without directory, entries age out, invalid snapshots fail nonzero")
        unavailable = peers()
        assert unavailable.returncode != 0 and relay["url"] in unavailable.stderr, unavailable
        assert not unavailable.stdout, unavailable
        print("peers: stopped directory returned nonzero with its URL")
        start("rendezvous-empty", ["rendezvous", "-c", rendezvous],
              f"iroh rendezvous ready relay_https={addr(https)} advertised={addr(https)} qad={addr(qad)}")
        assert listing(peers()) == []
        assert listing(peers(via_relay=False)) == []
        replacement = cached_listing()
        assert replacement["peers"] == [] and replacement["observed_at_unix_ms"] > cached["observed_at_unix_ms"]
        direct_payload = direct_snapshot.read_text()
        processes[-1].terminate()
        processes[-1].wait(timeout=5)
        rendezvous_profile = json.loads(Path(rendezvous).read_text())
        rendezvous_profile["lookups"] = [denied_id]
        revoked = config("rendezvous-revoked", **rendezvous_profile)
        start("rendezvous-revoked", ["rendezvous", "-c", revoked],
              f"iroh rendezvous ready relay_https={addr(https)} advertised={addr(https)} qad={addr(qad)}")
        assert cached_listing(via_relay=False)["peers"] == []
        cache_error(peers(via_relay=False), "iroh_lookup_denied")
        cache_error(cache_cli("--cached", via_relay=False), "iroh_peers_cache_missing")
        cache_error(cache_cli("--cached"), "iroh_peers_cache_missing")
        result = run(["control", "--transport", "iroh", "--iroh-config", client, target, "@ping#42"],
                     cwd=home, env=env, capture_output=True, text=True, timeout=15)
        cache_error(result, "iroh_lookup_denied")
        vacant_before = set(cache_dir.glob("*.json"))
        assert listing(peers(key_path=denied_key, via_relay=False)) == []
        vacant = cached_listing(key_path=denied_key, via_relay=False)
        assert vacant["peers"] == [], vacant
        (vacant_snapshot,) = set(cache_dir.glob("*.json")) - vacant_before
        vacant_payload = json.loads(vacant_snapshot.read_text())
        vacant_snapshot.write_text(direct_payload)
        cache_error(cache_cli("--cached", key_path=denied_key, via_relay=False),
                    "iroh_peers_cache_corrupt")
        vacant_payload["observed_at_unix_ms"] -= 60_000
        vacant_snapshot.write_text(json.dumps(vacant_payload))
        cache_error(cache_cli("--cached", key_path=denied_key, via_relay=False),
                    "iroh_peers_cache_expired")
        print("peers: explicit refusal invalidates former reader snapshot; empty snapshot expires")
    finally:
        for child in reversed(processes):
            if child.poll() is None:
                os.killpg(child.pid, signal.SIGTERM)
                try:
                    child.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    os.killpg(child.pid, signal.SIGKILL)
                    child.wait(timeout=5)
            assert not Path(f"/proc/{child.pid}").exists()
        print("cleanup: owned subprocesses reaped")
    for port in (http, https):
        with socket.socket() as probe:
            assert probe.connect_ex(("127.0.0.1", port)) == errno.ECONNREFUSED
    for port in (directory, qad):
        with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
            probe.bind(("127.0.0.1", port))
    print("cleanup: relay TCP and directory/QAD UDP ports released")
assert not home.exists()
print("cleanup: temporary HOME and identities removed")
