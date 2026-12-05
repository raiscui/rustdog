"""rustdog#224 acceptance harness: explicit IPv6 bulk upload over iroh.

Drives the formal CLI (`rdog control --transport iroh --put`) against a real
rendezvous + relay + daemon triple, all inside one network namespace whose only
non-loopback addresses are the ULA pair fd00:9::1/64 and fd00:9::2/64. The
caller owns the namespace; this script owns the processes.

    python3 tests/manual/iroh_v6_bulk.py <rdog-binary> <scratch-dir>

Assertions, all on observable state:
  - the rendezvous logs exactly one registered candidate, and it is the v6 socket
  - `rdog control --put` exits 0
  - the landed file's SHA-256 equals the payload's (65,536 bytes, non-empty)
  - the client evidence is `path_class=direct` with an fd00:9:: `direct_addr`
  - both halves of the evidence report `relay_bytes_zero` with all bytes moved
"""

import hashlib
import json
import os
import subprocess
import sys
import time
from pathlib import Path

binary = str(Path(sys.argv[1]).resolve(strict=True))
scratch = Path(sys.argv[2]).resolve()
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
    assert result.startswith(public_prefix) and len(result) == len(public_prefix) + 32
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

payload = bytes((byte % 251 for byte in range(SIZE)))
(home / "source.bin").write_bytes(payload)
sha = hashlib.sha256(payload).hexdigest()
print(f"payload sha256={sha} size={len(payload)}", flush=True)

env = dict(os.environ)
env.update(dict(HOME=str(home), USERPROFILE=str(home), TMPDIR=str(home),
                RDOG_LOG_LEVEL=os.environ.get("RAI1204_LOG", "debug")))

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
    assert len(registrations) == 1, f"expected exactly one registration: {registrations}"
    assert "fd00:9::2" in registrations[0], registrations[0]
    print(f"registered candidate: {registrations[0].split('candidates=')[-1].strip()}", flush=True)

    client_evidence = home / "bulk-path.client.json"
    remote = home / "landed.bin"
    cmd = [binary, "control", "--transport", "iroh", "--iroh-config", str(home / "client.json"),
           TARGET, "--put", str(home / "source.bin"), "--remote-path", str(remote),
           "--bulk-path-json", str(client_evidence)]
    result = subprocess.run(cmd, capture_output=True, cwd=home, env=env, timeout=60)
    if result.returncode != 0:
        print(result.stderr.decode(errors="replace")[-2500:], flush=True)
    assert result.returncode == 0, f"put exit={result.returncode}"

    landed = remote.read_bytes()
    assert len(landed) == SIZE, f"landed size {len(landed)} != {SIZE}"
    landed_sha = hashlib.sha256(landed).hexdigest()
    assert landed_sha == sha, f"sha mismatch {landed_sha} != {sha}"
    print(f"landed sha256={landed_sha} (matches)", flush=True)

    evidence = json.loads(client_evidence.read_text())
    assert evidence["path_class"] == "direct", evidence["path_class"]
    assert evidence["direct_addr"] and "fd00:9::" in evidence["direct_addr"], evidence["direct_addr"]
    assert evidence["bulk_bytes"] == SIZE, evidence["bulk_bytes"]
    assert evidence["chunks"] > 0
    print(f"client: path_class=direct direct_addr={evidence['direct_addr']} "
          f"bulk_bytes={evidence['bulk_bytes']} verdict={evidence['verdict']}", flush=True)

    daemon_evidence_path = home / "bulk-path.daemon.json"
    assert daemon_evidence_path.exists(), "daemon evidence missing"
    daemon_evidence = json.loads(daemon_evidence_path.read_text())
    assert daemon_evidence["path_class"] == "direct"
    assert daemon_evidence["direct_addr"] and "fd00:9::" in daemon_evidence["direct_addr"]
    assert daemon_evidence["bulk_bytes"] == SIZE
    print(f"daemon: path_class=direct direct_addr={daemon_evidence['direct_addr']} "
          f"bulk_bytes={daemon_evidence['bulk_bytes']} verdict={daemon_evidence['verdict']}", flush=True)

    assert evidence["verdict"] == "relay_bytes_zero", evidence["verdict"]
    assert daemon_evidence["verdict"] == "relay_bytes_zero", daemon_evidence["verdict"]

    print("PROOF: authenticated direct put over explicit IPv6 — bytes and SHA-256 agree at both ends, "
          "relay_bytes_zero on both halves", flush=True)
finally:
    for proc in processes:
        proc.kill()
    for proc in processes:
        proc.wait()
