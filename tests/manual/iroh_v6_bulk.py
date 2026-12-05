"""rustdog#224 acceptance harness: explicit IPv6 bulk upload over iroh.

Drives the formal CLI (`rdog control --transport iroh --put`) against a real
rendezvous + relay + daemon triple inside one network namespace whose only
non-loopback addresses are the ULA pair fd00:9::1/64 and fd00:9::2/64. The
caller owns the namespace; this script owns the processes.

    python3 tests/manual/iroh_v6_bulk.py <rdog-binary> <scratch-dir>
    python3 tests/manual/iroh_v6_bulk.py --score-only

WHAT THIS PROVES, AND WHAT IT DOES NOT
--------------------------------------
Both ULA addresses are local to this one namespace, so the kernel routes every
packet between them over `local ... dev lo` — it never crosses the veth wire.
The harness records that decision and labels the topology after the reading, so
nothing here is claimed as two machines or as traffic over a link.

What it does prove is what the ticket asks for at the loopback tier: two
processes on explicitly configured IPv6 sockets complete an authenticated,
non-empty (65,536-byte) upload through the formal CLI, the selected data path
reports direct on the fd00:9:: tuple at both ends, and both the transferred
length and SHA-256 agree. Cross-network native IPv6 stays unproven.

HOW THE RESULT IS DECIDED
-------------------------
One upload, one observation: the CLI exit, the landed file, and both evidence
halves are captured once and never injected. `evaluate` then reports which codes
those facts violate under the expected values. If the baseline violates anything
the run failed for real — there is no code path that can call that a caught
negative. Only a clean baseline goes on to the controls, which change exactly one
field of a copy of that same observation and re-run the same `evaluate`. A control
counts only when its targeted code is the only new one.

Nothing uses `assert`: under `python3 -O` those vanish and a run could then claim
a result it never checked. Every decision is an explicit branch with a printed
reason and a distinct exit code.
"""

import argparse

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
    "--score-only",
    action="store_true",
    help="exercise the scoring function alone (no network, no upload) and exit",
)
options = parser.parse_args()

if not options.score_only and (options.binary is None or options.scratch is None):
    parser.error("binary and scratch are required unless --score-only is given")

# ---------------------------------------------------------------------------
# Scoring: one pure function over (observed facts, expectation).
#
# Comparing a failure CODE against an injected label was not enough: the same code
# can come from a genuine defect unrelated to the injection, so "injection caught"
# and "the upload was already broken the same way" looked identical.
#
# The rule here is differential. `evaluate` is pure: given the facts this run
# actually observed plus one expectation, it returns the codes those facts
# violate. The baseline is evaluated first, on the untouched observation. If it
# violates anything the run simply failed — whatever label was passed. Only a
# clean baseline earns the negative controls, and those run on a **copy of the
# same observation** with exactly one field changed. A control counts only when
# the target code appears there and was absent from the baseline.
# ---------------------------------------------------------------------------
EXIT_PASS = 0
EXIT_REAL_FAILURE = 1
EXIT_NEGATIVE_CAUGHT = 3
EXIT_SELF_CHECK_BROKEN = 4

LANDED_SHA = "landed-sha"
LANDED_PATH = "landed-path"
LANDED_LENGTH = "landed-length"
CLI_EXIT = "cli-exit"
CLIENT_PATH_CLASS = "client-path-class"
CLIENT_DIRECT_ADDR = "client-direct-addr"
CLIENT_BULK_BYTES = "client-bulk-bytes"
CLIENT_CHUNKS = "client-chunks"
CLIENT_VERDICT = "client-verdict"
DAEMON_PATH_CLASS = "daemon-path-class"
DAEMON_DIRECT_ADDR = "daemon-direct-addr"
DAEMON_BULK_BYTES = "daemon-bulk-bytes"
DAEMON_VERDICT = "daemon-verdict"


def _half(half, label, expect):
    """Codes violated by one evidence half. Missing evidence is its own code."""
    if half is None:
        return [f"{label}-evidence"]
    out = []
    if half.get("path_class") != "direct":
        out.append(f"{label}-path-class")
    if "fd00:9::" not in (half.get("direct_addr") or ""):
        out.append(f"{label}-direct-addr")
    if half.get("bulk_bytes") != expect["size"]:
        out.append(f"{label}-bulk-bytes")
    if label == "client" and not (half.get("chunks") or 0) > 0:
        out.append(f"{label}-chunks")
    if half.get("verdict") != "relay_bytes_zero":
        out.append(f"{label}-verdict")
    return out


def evaluate(observation, expect):
    """Pure: which codes do these observed facts violate under this expectation?"""
    codes = []
    if observation.get("cli_exit") != 0:
        codes.append(CLI_EXIT)
    landed = observation.get("landed")
    if landed is None:
        codes.append(LANDED_PATH)
    else:
        if len(landed) != expect["size"]:
            codes.append(LANDED_LENGTH)
        if hashlib.sha256(landed).hexdigest() != expect["sha"]:
            codes.append(LANDED_SHA)
    codes.extend(_half(observation.get("client"), "client", expect))
    codes.extend(_half(observation.get("daemon"), "daemon", expect))
    return codes


def _mutate(observation, field):
    """One-field change on a copy. Never touches the observation that was measured."""
    copy = dict(observation)
    landed = observation.get("landed")
    if field == "sha":
        if landed is None:
            return None
        flip = bytearray(landed)
        flip[0] ^= 0xFF
        copy["landed"] = bytes(flip)
    elif field == "path":
        copy["landed"] = None
    elif field == "length":
        if landed is None:
            return None
        copy["landed"] = landed[:-1]
    else:
        raise ValueError(field)
    return copy


# Each control names the field it perturbs and the EXACT set of codes that must
# newly appear. Exact sets matter: the length control necessarily reports two
# codes, and accepting "anything except a lone landed-sha" would also accept a
# mutation that changed nothing at all.
#
# A row whose required set is empty could never be load-bearing, so that shape is
# rejected outright rather than run; `refute_control` demonstrates the refusal.
CONTROLS = (
    ("sha", "sha", frozenset({LANDED_SHA})),
    ("path", "path", frozenset({LANDED_PATH})),
    # Length corruption breaks the length too, so the sha code cannot arrive alone.
    ("sha", "length", frozenset({LANDED_LENGTH, LANDED_SHA})),
)


def refute_control(must):
    """A control is load-bearing only if it demands at least one code.

    Used as the guard on CONTROLS and shown by --score-only: were a row to require
    nothing, a mutation that changed nothing would satisfy it and the run would
    print PROOF having checked nothing.
    """
    return bool(must)


def self_check(observation, expect):
    """Baseline first, then one-field controls on copies of the same observation."""
    baseline = evaluate(observation, expect)
    rows = []
    if baseline:
        return EXIT_REAL_FAILURE, baseline, rows
    for name, field, must in CONTROLS:
        if not refute_control(must):
            rows.append((name, field, must, "control_requires_nothing", False))
            continue
        mutated = _mutate(observation, field)
        if mutated is None:
            rows.append((name, field, must, "mutation_not_applicable", False))
            continue
        codes = evaluate(mutated, expect)
        newly = frozenset(code for code in codes if code not in baseline)
        rows.append((name, field, must, ",".join(sorted(newly)) or "none", newly == must))
    return (EXIT_PASS if all(row[-1] for row in rows) else EXIT_SELF_CHECK_BROKEN), baseline, rows


def finish(exit_code):
    """Stop the children, print the scored outcome, exit with its code."""
    for proc in processes:
        proc.kill()
    for proc in processes:
        proc.wait()
    if exit_code == EXIT_PASS:
        print(
            "PROOF: authenticated direct put over explicit IPv6 — the selected data path is the "
            "fd00:9:: tuple at both ends, 65,536 bytes and SHA-256 agree on the landed file, "
            "relay_bytes_zero on both halves. This run's own one-field controls each produced "
            "exactly the code set they declare — including the length control, which necessarily "
            "reports both landed-length and landed-sha rather than the sha code alone — so each "
            "control is shown to be load-bearing. Topology: both ULAs are local to one "
            f"namespace (route: {route_reading or 'unread'}), so this is the loopback tier, "
            "not a link test.",
            flush=True,
        )
    sys.exit(exit_code)


def score_only():
    """Show the scoring function alone, with no network and no upload.

    Every row is a scoring decision over facts, not a claim about a network: the
    rows that say a real defect is a real defect are the point, because that is
    what the old label-matching could not express.
    """
    size = 65536
    good = bytes((byte % 251 for byte in range(size)))
    expect = {"sha": hashlib.sha256(good).hexdigest(), "size": size}

    def half(addr):
        return {"path_class": "direct", "direct_addr": addr, "bulk_bytes": size,
                "chunks": 1, "verdict": "relay_bytes_zero"}

    def observed(landed=good, cli=0, client=None, daemon=None):
        return {"cli_exit": cli,
                "landed": landed,
                "client": client or half("ip:[fd00:9::2]:1"),
                "daemon": daemon or half("ip:[fd00:9::1]:2")}

    # The refutation first: a control row that requires nothing would accept a
    # mutation that changed nothing, so that shape is refused outright.
    print(f"refute_control(empty set) = {refute_control(frozenset())} (must be False)",
          flush=True)
    print(f"refute_control({{'{LANDED_SHA}'}}) = "
          f"{refute_control(frozenset({LANDED_SHA}))} (must be True)", flush=True)

    cases = [
        ("clean sample", observed()),
        ("real: file missing", observed(landed=None)),
        ("real: sha wrong", observed(landed=bytes([0]) * size)),
        ("real: length short", observed(landed=good[:-1])),
        ("real: cli failed", observed(cli=1)),
        ("real: peer not direct", observed(client=dict(half("ip:[fd00:9::2]:1"),
                                                       path_class="relay"))),
    ]
    print(f"interpreter: __debug__={__debug__} "
          f"(bare assert statements are {'active' if __debug__ else 'stripped'})", flush=True)
    for label, observation in cases:
        baseline = evaluate(observation, expect)
        if baseline:
            print(f"score case: {label:<26} baseline={','.join(baseline)} → "
                  f"exit={EXIT_REAL_FAILURE} checks_failed", flush=True)
            continue
        code, _, rows = self_check(observation, expect)
        joined = "; ".join(f"{name}/{field}→{newly} (must {','.join(sorted(must)) or 'empty'})"
                           for name, field, must, newly, _ in rows)
        print(f"score case: {label:<26} baseline=none controls=[{joined}] → exit={code}",
              flush=True)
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
    # Setup facts are captured, not scored here: a bad setup still has to reach the
    # one scoring function so that every failure has a single, readable cause.
    setup_codes = []
    if len(registrations) != 1:
        setup_codes.append("registration-count")
        print(f"setup: expected exactly one registration line, saw {len(registrations)}",
              flush=True)
    elif "fd00:9::2" not in registrations[0]:
        setup_codes.append("registered-candidate")
        print(f"setup: registered candidate is not the v6 socket: {registrations[0]}", flush=True)
    else:
        print(f"registered candidate: {registrations[0].split('candidates=')[-1].strip()}",
              flush=True)

    # Name the tier from the kernel's reading, never from the diagram: if the
    # destination is local, this run is the loopback tier and may not be called a link.
    if route_reading is None:
        setup_codes.append("route-reading")
        print(f"setup: route reading unavailable: {route_problem}", flush=True)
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

    # Gather what this upload actually produced, exactly once. The path, the SHA and
    # the two evidence halves are facts, not expectations: nothing here is injected,
    # so the observation is the same whether or not a control was requested.
    landed = remote.read_bytes() if remote.exists() else None
    if landed is not None:
        print(f"landed sha256={hashlib.sha256(landed).hexdigest()} size={len(landed)}",
              flush=True)
    else:
        print(f"landed file missing at {remote}", flush=True)
    client_half = json.loads(client_evidence.read_text()) if client_evidence.exists() else None
    daemon_evidence_path = home / "bulk-path.daemon.json"
    daemon_half = (json.loads(daemon_evidence_path.read_text())
                   if daemon_evidence_path.exists() else None)
    for label, half in (("client", client_half), ("daemon", daemon_half)):
        if half:
            print(f"{label}: path_class={half.get('path_class')} "
                  f"direct_addr={half.get('direct_addr')} "
                  f"bulk_bytes={half.get('bulk_bytes')} verdict={half.get('verdict')}",
                  flush=True)

    observation = {
        "cli_exit": result.returncode,
        "landed": landed,
        "client": client_half,
        "daemon": daemon_half,
    }
    expected = {"sha": sha, "size": SIZE}

    # Baseline first, on this untouched observation. A run whose own upload was
    # already broken reports a real failure and never consults the controls.
    baseline = setup_codes + evaluate(observation, expected)
    if baseline:
        for code in baseline:
            print(f"FAIL[{code}]: observed fact violated the expected value", flush=True)
        print(f"RESULT: checks_failed exit={EXIT_REAL_FAILURE}", flush=True)
        finish(EXIT_REAL_FAILURE)

    print("baseline: this upload's own facts pass; running the one-field controls",
          flush=True)
    _, _, rows = self_check(observation, expected)
    for name, field, must, newly, ok in rows:
        verdict_word = "ok" if ok else "BROKEN"
        required = ",".join(sorted(must)) or "none (refutation)"
        print(f"control {name}/{field}: newly={newly} required={required} {verdict_word}",
              flush=True)
    if not all(row[-1] for row in rows):
        print("RESULT: self_check_broken — the checks cannot tell these apart, which is a "
              "defect in the checks themselves", flush=True)
        finish(EXIT_SELF_CHECK_BROKEN)

    print(f"landed sha256={hashlib.sha256(landed).hexdigest()} (matches expected)", flush=True)
    print(f"RESULT: pass exit={EXIT_PASS}", flush=True)
    finish(EXIT_PASS)
    finish(options.negative)
finally:
    for proc in processes:
        proc.kill()
    for proc in processes:
        proc.wait()
