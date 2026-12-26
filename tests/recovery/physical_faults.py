"""Linux physical-recovery failure tests. Requires strace with path filters and injection."""
import argparse
from pathlib import Path
import subprocess
import tempfile

from physical_packages import Deployment, check_rows, initialize, write_rejected


def inject(node, job, path, syscall, occurrence, fault):
    trace = node.directory / "fault.trace"
    # strace filters a rename by its random temporary source. Check the
    # destination on the actual injected call instead.
    paths = [] if syscall == "renameat" else ["-P", str(path)]
    args = ["strace", "-f", "-o", str(trace), *paths, "-e", "trace=" + syscall,
            "-e", f"inject={syscall}:{fault}:when={occurrence}", *node.command(job)]
    result = subprocess.run(args, cwd=node.directory, env=node.env, capture_output=True, timeout=120)
    evidence = trace.read_text()
    if syscall == "renameat":
        assert any(path.name in line and "INJECTED" in line for line in evidence.splitlines()), evidence
    assert result.returncode != 0 and ("INJECTED" in evidence or "killed by SIGKILL" in evidence), (
        result.stderr.decode(), evidence[-1200:])


def run(binary, policy, root):
    owner = Deployment(binary, root / "source", policy)
    control = owner.directory / "storage" / "instance.control"
    inject(owner, None, control, "renameat", 2, "error=ENOSPC")
    with owner.server() as client:
        initialize(client)
    print("interrupted first startup resumed under its original identity", flush=True)

    bad = root / "out-of-space"
    inject(owner, dict(action="backup", destination=str(bad)), bad / "data",
           "write", 2, "error=ENOSPC")
    assert not (bad / "manifest").exists()
    with owner.server() as client:
        check_rows(client, 10)
        client.execute("update events set value=11 where id=1")
    base = root / "base"
    owner.job("backup", destination=str(base))
    print("out-of-space export left no manifest and the primary stayed usable", flush=True)

    follower = Deployment(binary, root / "standby", policy)
    plan = dict(action="restore", base=str(base), following=True)
    record = follower.directory / "storage" / "instance.control"
    inject(follower, plan, record, "renameat", 2, "error=ENOSPC")
    assert "incomplete" in follower.job(None, fail=True)
    target = follower.job("restore", base=str(base), following=True)
    with follower.server() as client:
        check_rows(client, 11)
        write_rejected(client)
    print("failed generation selection stayed closed and restore retried", flush=True)

    proof = root / "proof"
    fence = dict(action="fence", successor=target["instance"], proof=str(proof))
    inject(owner, fence, proof, "write", 1, "signal=SIGKILL")
    assert "forbids" in owner.job(None, fail=True)
    fence["proof"] = str(root / "retried")
    owner.job(**fence)
    print("writer killed during proof output stayed fenced and reissued proof", flush=True)

    promote = dict(action="promote", proof=fence["proof"])
    inject(follower, promote, record, "renameat", 2, "error=ENOSPC")
    assert "forbids" in follower.job(None, fail=True)
    assert "forbids" in owner.job(None, fail=True)
    follower.job(**promote)
    with follower.server() as client:
        check_rows(client, 11)
        client.execute("update events set value=12 where id=1")
    with follower.server() as client:
        check_rows(client, 12)
    assert "forbids" in owner.job(None, fail=True)
    print("failed promotion stayed closed and exactly one writer reopened after retry", flush=True)
    control.unlink()
    assert "missing role" in owner.job(None, fail=True)
    print("missing role on a previously published writer failed closed", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("policy", type=Path)
    options = parser.parse_args()
    with tempfile.TemporaryDirectory() as tmp:
        run(options.binary.resolve(), options.policy.resolve(), Path(tmp))
