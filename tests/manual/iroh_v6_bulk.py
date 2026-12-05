"""rustdog#224 acceptance harness: explicit IPv6 bulk upload over iroh.

Drives the formal CLI (`rdog control --transport iroh --put`) against a real
rendezvous + relay + daemon triple inside one network namespace whose only
non-loopback addresses are the ULA pair fd00:9::1/64 and fd00:9::2/64. The
caller owns the namespace; this script owns the processes.

    python3 tests/manual/iroh_v6_bulk.py <rdog-binary> <scratch-dir>

WHAT THIS PROVES, AND WHAT IT DOES NOT
--------------------------------------
Both ULA addresses are local to this one namespace, so the kernel routes every
packet between them over `local ... dev lo` — it never crosses the veth wire.
The harness records that decision (`ip -6 route get`) in its output and labels
the topology after the reading, so nothing here is claimed as two machines or
as traffic over a link.

What it does prove is what the ticket asks for at the loopback tier: two
processes on an explicitly configured IPv6 socket complete an authenticated,
non-empty (65,536-byte) upload through the formal CLI, the selected data path
reports direct on the fd00:9:: tuple at both ends, and both the transferred
length and SHA-256 agree. Cross-network native IPv6 stays unproven; this
fixture is not evidence for it.

Every check below is an explicit branch that prints a reason and exits non-zero.
None of them is a bare `assert`: under `python3 -O` assertions vanish and the
harness would then print PROOF for a run that failed. The negative controls
(`--negative sha` / `--negative path`) exist so that behaviour is testable in
both modes.
"""

import argparse

import hashlib
import json
import os
import subprocess
import sys
import time
from pathlib import Path

parser = argparse.ArgumentParser(add_help=True)
parser.add_argument("binary", nargs="?")
parser.add_argument("scratch", nargs="?")
parser.add_argument(
    "--negative",
    choices=["sha", "path"],
    help="deliberately corrupt the expected value so the harness must fail; "
         "used to prove the checks still fire under python3 -O",
)
parser.add_argument(
    "--negative-uncaught-demo",
    action="store_true",
    help="run the real upload but skip the injection, so the negative label must report "
         "itself as not caught; demonstrates the two outcomes are distinguishable",
)
parser.add_argument(
    "--score-only",
    action="store_true",
    help="score synthetic FAILURES through the same pure function used by a real run, "
         "with no network and no upload; used to demonstrate the negative-control states",
)
options = parser.parse_args()

if not options.score_only and (options.binary is None or options.scratch is None):
    parser.error("binary and scratch are required unless --score-only is given")

# Every check lands here as a (code, message) pair. `code` is what makes a
# negative control verifiable: a negative run counts only when the failure that
# fired is the one its injection targets, so "the label itself caused exit 1"
# can never be scored as "the check caught it".
FAILURES = []

# A negative run that never fired the check it targets is a distinct outcome from
# a negative run that did. Same command, two very different meanings.
EXIT_CHECK_FAILED = 1
EXIT_NEGATIVE_EXPECTED = 3
EXIT_NEGATIVE_NOT_CAUGHT = 4

NEGATIVE_TARGET = {"sha": "landed-sha", "path": "landed-path"}
NEGATIVE_EXPECTED_REASON = {
    "sha": "landed sha256",
    "path": "landed file missing",
}


def check(condition, code, message):
    """One explicit pass/fail branch. Never optimised away, unlike `assert`."""
    if not condition:
        print(f"FAIL[{code}]: {message}", flush=True)
        FAILURES.append((code, message))
    return bool(condition)


def verdict(negative):
    """Pure scoring: the exit code and reason, with no I/O and no network.

    Split out so the decision can be exercised directly (`--score-only`) instead
    of being inferred from a whole upload run.
    """
    if negative is None:
        return (0, "pass") if not FAILURES else (EXIT_CHECK_FAILED, "checks_failed")
    target = NEGATIVE_TARGET[negative]
    if not FAILURES:
        return EXIT_NEGATIVE_NOT_CAUGHT, "negative_not_caught"
    if any(code == target for code, _ in FAILURES):
        return EXIT_NEGATIVE_EXPECTED, "negative_caught"
    return EXIT_NEGATIVE_NOT_CAUGHT, "negative_caught_a_different_failure"


def finish(negative):
    """Print the outcome, then exit with the code the verdict names."""
    for proc in processes:
        proc.kill()
    for proc in processes:
        proc.wait()
    code, reason = verdict(negative)
    if reason == "pass":
        print(
            "PROOF: authenticated direct put over explicit IPv6 — the selected data path is the "
            "fd00:9:: tuple at both ends, 65,536 bytes and SHA-256 agree on the landed file, "
            "relay_bytes_zero on both halves. Topology: both ULAs are local to one namespace "
            f"(route: {route_reading or 'unread'}), so this is the loopback tier, not a link test.",
            flush=True,
        )
    elif reason == "checks_failed":
        print(f"RESULT: FAIL ({len(FAILURES)} check(s)) — no proof emitted", flush=True)
    elif reason == "negative_caught":
        for failure_code, message in FAILURES:
            if failure_code == NEGATIVE_TARGET[negative]:
                print(f"NEGATIVE: --negative {negative} caught the injected change as expected: "
                      f"{message}", flush=True)
    else:
        print(f"NEGATIVE: --negative {negative} was NOT caught — no failure from "
              f"'{NEGATIVE_TARGET[negative]}' fired, so this run proves nothing about that check",
              flush=True)
    print(f"RESULT: {reason} exit={code}", flush=True)
    sys.exit(code)



def score_only():
    """Demonstrate the four outcomes the negative-control scoring can return.

    Same `verdict` the real run calls, so this is the scoring function itself and
    not a second copy of its rules. No interface, no upload, no processes.
    """
    cases = [
        ("clean run", [], None),
        ("real bug, no injection", [("landed-sha", "sha mismatch")], None),
        ("negative sha, caught", [("landed-sha", "sha mismatch")], "sha"),
        ("negative sha, something else broke", [("cli-exit", "exit 1")], "sha"),
        ("negative sha, not caught", [], "sha"),
        ("negative path, caught", [("landed-path", "missing")], "path"),
        ("negative path, not caught", [], "path"),
    ]
    print(f"interpreter: __debug__={__debug__} "
          f"(bare assert statements are {'active' if __debug__ else 'stripped'})", flush=True)
    for label, failures, negative in cases:
        saved = FAILURES[:]
        FAILURES[:] = failures
        code, reason = verdict(negative)
        FAILURES[:] = saved
        print(f"score case: {label:<38} exit={code} reason={reason}", flush=True)
    print("RESULT: score_only exit=0", flush=True)
    sys.exit(0)


if options.score_only:
    score_only()

binary = str(Path(options.binary).resolve(strict=True))
scratch = Path(options.scratch).resolve()
scratch.mkdir(parents=True, exist_ok=True)

# The harness writes throwaway private keys into the scratch tree. Refuse a
# scratch inside the repository outright: committed key material stays in
# history even after removal, so this is a hard stop, not a warning.
anchor = scratch
inside_repo = False
while True:
    if (anchor / ".git").exists():
        inside_repo = scratch != anchor or True
        break
    if anchor.parent == anchor:
        break
    anchor = anchor.parent
if inside_repo:
    print(f"error: scratch dir {scratch} is inside a git repository; "
          "use a scratch outside the tracked tree (e.g. $(mktemp -d))", flush=True)
    sys.exit(2)

TARGET = "lab/v6"
SIZE = 65536


def free_udp6():
    import socket
    sock = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
    sock.bind(("fd00:9::2", 0))
    port = sock.getsockname()[1]
    sock.close()
    return port


def free_tcp6():
    import socket
    sock = socket.socket(socket.AF_INET6, socket.SOCK_STREAM)
    sock.bind(("fd00:9::2", 0))
    port = sock.getsockname()[1]
    sock.close()
    return port


def identity(home, label):
    """A fresh throwaway Ed25519 seed for this run, and nothing else.

    Written to the run directory and never read back out of it. `os.urandom` is
    a CSPRNG per invocation, so two runs never share an identity; the seed is
    only ever a test fixture, never an organisation, shared, or real credential.
    """
    seed = os.urandom(32)
    private = home / (label + ".key")
    private.write_bytes(seed)
    private_prefix = bytes.fromhex("302e020100300506032b657004220420")
    public_prefix = bytes.fromhex("302a300506032b6570032100")
    result = subprocess.run(
        ["openssl", "pkey", "-inform", "DER", "-pubout", "-outform", "DER"],
        input=private_prefix + seed, capture_output=True, check=True, timeout=5,
    ).stdout
    if not (result.startswith(public_prefix) and len(result) == len(public_prefix) + 32):
        print("error: openssl did not return an Ed25519 public key for a test identity", flush=True)
        sys.exit(2)
    return str(private), result[len(public_prefix):].hex()


def wait_for(proc, logfile, marker, budget=40):
    until = time.monotonic() + budget
    while time.monotonic() < until:
        text = logfile.read_text(errors="replace")
        if proc.poll() is not None:
            raise RuntimeError(f"{marker}: process exited {proc.returncode}: {text[-3000:]}")
        if marker in text:
            return
        time.sleep(0.05)
    raise RuntimeError(f"{marker}: timed out: {logfile.read_text(errors='replace')[-3000:]}")


# Each run gets its own brand-new private directory. Never reuse, clear, or
# follow anything that was already under the scratch root: the caller may keep
# other files there, and a symlink planted as `home` must not redirect a
# delete onto someone else's tree. Nothing below this point deletes a path the
# caller created.
import tempfile

run_dir = Path(tempfile.mkdtemp(prefix="iroh-v6-bulk-", dir=scratch))
home = run_dir
print(f"run dir: {home}", flush=True)

rendezvous_key, rendezvous_id = identity(home, "rendezvous")
daemon_key, daemon_id = identity(home, "daemon")
client_key, client_id = identity(home, "client")

# A self-signed EC certificate for the fake `v6relay` name, valid one day, and
# trusted only by the three profiles written below via `root_cert`. It is not a
# CA, it chains to nothing, and no store on this machine or any other is touched.
cert, key = home / "relay.pem", home / "relay-key.pem"
subprocess.run(
    ["openssl", "req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:P-256",
     "-nodes", "-subj", "/CN=localhost",
     "-addext", "subjectAltName=DNS:v6relay",
     "-addext", "basicConstraints=critical,CA:FALSE",
     "-days", "1", "-keyout", str(key), "-out", str(cert)],
    capture_output=True, check=True, timeout=5,
)

directory_port, http_port, https_port, qad_port = (
    free_udp6(), free_tcp6(), free_tcp6(), free_udp6())

relay = dict(url=f"https://v6relay:{https_port}", qad_port=qad_port, root_cert=str(cert))
directory = dict(id=rendezvous_id, addr=f"[fd00:9::2]:{directory_port}")

rendezvous_cfg = dict(
    key_file=rendezvous_key,
    bind=f"[fd00:9::2]:{directory_port}",
    relay_http=f"[fd00:9::2]:{http_port}",
    relay_https=f"[fd00:9::2]:{https_port}",
    qad=f"[fd00:9::2]:{qad_port}",
    relay_cert=str(cert),
    relay_key=str(key),
    registrations={TARGET: daemon_id},
    lookups=[client_id],
    routable=True,
    # Registrations must carry the hostname spelling: rustls cannot build a
    # ServerName from a bracketed v6 literal, so peers dial the relay by name.
    registry_relay=f"https://v6relay:{https_port}",
)
policy = home / "policy.json"
policy.write_text(json.dumps(dict(allow=[client_id], revoked=[], terminate=[], parties=[])))
daemon_cfg = dict(
    key_file=daemon_key,
    directory=directory,
    relay=relay,
    name=TARGET,
    allow=[client_id],
    policy_file=str(policy),
    routable=True,
    bind="[fd00:9::2]:0",
)
client_cfg = dict(
    key_file=client_key,
    directory=directory,
    relay=relay,
    path="direct",
    routable=True,
    bind="[fd00:9::1]:0",
)
(home / "rendezvous.json").write_text(json.dumps(rendezvous_cfg))
(home / "daemon.json").write_text(json.dumps(daemon_cfg))
(home / "client.json").write_text(json.dumps(client_cfg))

def route_reading_for(target):
    """The kernel's own decision for this address, read inside our namespace.

    Used to name the topology after reality instead of after intent: if the
    destination is local, the reading says `local ... dev lo` and nothing may be
    called a link or two-machine result.
    """
    try:
        out = subprocess.run(["ip", "-6", "route", "get", target],
                             capture_output=True, text=True, timeout=5)
    except (OSError, subprocess.SubprocessError) as err:
        return None, f"could not read the route table: {err}"
    text = out.stdout.strip()
    if out.returncode != 0 or not text:
        return None, f"route lookup failed (exit {out.returncode}): {out.stderr.strip()}"
    return text, None


route_reading, route_problem = route_reading_for("fd00:9::2")
if route_problem:
    print(f"topology: route unreadable — {route_problem}", flush=True)
else:
    print(f"topology: ip -6 route get fd00:9::2 → {route_reading}", flush=True)

payload = bytes((byte % 251 for byte in range(SIZE)))
(home / "source.bin").write_bytes(payload)
sha = hashlib.sha256(payload).hexdigest()
print(f"payload sha256={sha} size={len(payload)}", flush=True)

env = dict(os.environ)
env.update(dict(HOME=str(home), USERPROFILE=str(home), TMPDIR=str(home),
                RDOG_LOG_LEVEL=os.environ.get("RAI1204_LOG", "debug")))

print(f"interpreter: __debug__={__debug__} "
      f"(bare assert statements are {'active' if __debug__ else 'stripped'})", flush=True)

processes = []


def spawn(name, args):
    log = open(home / f"{name}.log", "wb")
    proc = subprocess.Popen([binary] + args, stdout=log, stderr=subprocess.STDOUT,
                            cwd=home, env=env, stdin=subprocess.DEVNULL)
    processes.append(proc)
    return proc, home / f"{name}.log"


try:
    rendezvous, rendezvous_log = spawn("rendezvous", ["rendezvous", "-c", str(home / "rendezvous.json")])
    wait_for(rendezvous, rendezvous_log, "iroh rendezvous ready")
    daemon, daemon_log = spawn("daemon", ["daemon", "--transport", "iroh", "-c", str(home / "daemon.json")])
    wait_for(daemon, daemon_log, "iroh daemon registered")

    registrations = [line for line in rendezvous_log.read_text(errors="replace").splitlines()
                     if "candidates=" in line]
    if check(len(registrations) == 1, "registration-count",
             f"expected exactly one registration line, saw {len(registrations)}"):
        if check("fd00:9::2" in registrations[0], "registered-candidate",
                 f"registered candidate is not the v6 socket: {registrations[0]}"):
            print(f"registered candidate: {registrations[0].split('candidates=')[-1].strip()}",
                  flush=True)

    # The topology reading must match the shape the claims are written for. If the
    # kernel says the destination is local, the run is the loopback tier and may
    # not be described as a link; if it says otherwise, say so rather than assume.
    if route_reading is None:
        check(False, "route-reading", f"route reading unavailable: {route_problem}")
    else:
        local = " local " in f" {route_reading} " or route_reading.startswith("local ")
        print(f"route class: {'local (loopback tier)' if local else 'non-local (leaves this host)'}",
              flush=True)

    client_evidence = home / "bulk-path.client.json"
    remote = home / "landed.bin"
    cmd = [binary, "control", "--transport", "iroh", "--iroh-config", str(home / "client.json"),
           TARGET, "--put", str(home / "source.bin"), "--remote-path", str(remote),
           "--bulk-path-json", str(client_evidence)]
    result = subprocess.run(cmd, capture_output=True, cwd=home, env=env, timeout=60)
    if result.returncode != 0:
        print(result.stderr.decode(errors="replace")[-2500:], flush=True)
    check(result.returncode == 0, "cli-exit", f"rdog control --put exited {result.returncode}")

    inject = options.negative is not None and not options.negative_uncaught_demo
    expected_sha = sha if not (inject and options.negative == "sha") else ("0" * len(sha))
    expected_remote = remote if not (inject and options.negative == "path") else (home / "never-written.bin")

    if not expected_remote.exists():
        check(False, "landed-path", f"landed file missing at {expected_remote}")
    else:
        landed = expected_remote.read_bytes()
        check(len(landed) == SIZE, "landed-length", f"landed size {len(landed)} != {SIZE}")
        landed_sha = hashlib.sha256(landed).hexdigest()
        if check(landed_sha == expected_sha, "landed-sha",
                 f"landed sha256 {landed_sha} != expected {expected_sha}"):
            print(f"landed sha256={landed_sha} (matches)", flush=True)

    if not client_evidence.exists():
        check(False, "client-evidence", f"client evidence missing at {client_evidence}")
    else:
        evidence = json.loads(client_evidence.read_text())
        if check(evidence.get("path_class") == "direct", "client-path-class",
                 f"client path_class is {evidence.get('path_class')!r}, not 'direct'"):
            addr = evidence.get("direct_addr") or ""
            check("fd00:9::" in addr, "client-direct-addr",
                  f"client direct_addr is not an fd00:9:: tuple: {addr!r}")
            check(evidence.get("bulk_bytes") == SIZE, "client-bulk-bytes",
                  f"client bulk_bytes is {evidence.get('bulk_bytes')!r}, not {SIZE}")
            check((evidence.get("chunks") or 0) > 0, "client-chunks",
                  f"client chunks is {evidence.get('chunks')!r}, not positive")
            check(evidence.get("verdict") == "relay_bytes_zero", "client-verdict",
                  f"client verdict is {evidence.get('verdict')!r}")
            print(f"client: path_class=direct direct_addr={addr} "
                  f"bulk_bytes={evidence.get('bulk_bytes')} verdict={evidence.get('verdict')}",
                  flush=True)

    daemon_evidence_path = home / "bulk-path.daemon.json"
    if not daemon_evidence_path.exists():
        check(False, "daemon-evidence", f"daemon evidence missing at {daemon_evidence_path}")
    else:
        daemon_evidence = json.loads(daemon_evidence_path.read_text())
        if check(daemon_evidence.get("path_class") == "direct", "daemon-path-class",
                 f"daemon path_class is {daemon_evidence.get('path_class')!r}, not 'direct'"):
            addr = daemon_evidence.get("direct_addr") or ""
            check("fd00:9::" in addr, "daemon-direct-addr",
                  f"daemon direct_addr is not an fd00:9:: tuple: {addr!r}")
            check(daemon_evidence.get("bulk_bytes") == SIZE, "daemon-bulk-bytes",
                  f"daemon bulk_bytes is {daemon_evidence.get('bulk_bytes')!r}, not {SIZE}")
            check(daemon_evidence.get("verdict") == "relay_bytes_zero", "daemon-verdict",
                  f"daemon verdict is {daemon_evidence.get('verdict')!r}")
            print(f"daemon: path_class=direct direct_addr={addr} "
                  f"bulk_bytes={daemon_evidence.get('bulk_bytes')} "
                  f"verdict={daemon_evidence.get('verdict')}", flush=True)

    finish(options.negative)
finally:
    for proc in processes:
        proc.kill()
    for proc in processes:
        proc.wait()
