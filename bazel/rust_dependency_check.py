"""Compare the Cargo workspace's direct local dependencies with the approved graph."""

import json
from pathlib import Path
import sys


def main(graph_path, policy_path, stamp_path):
    graph = json.loads(graph_path.read_text(encoding="utf-8"))
    policy = {}
    current_crate = None
    for number, line in enumerate(policy_path.read_text(encoding="utf-8").splitlines(), 1):
        line = line.partition("#")[0].rstrip()
        if not line:
            current_crate = None
            continue
        if line[0].isspace():
            if current_crate is None or ":" in line:
                sys.exit(f"{policy_path}:{number}: expected dependencies under a crate entry")
            policy[current_crate].update(line.split())
            continue
        name, separator, dependencies = line.partition(":")
        if not separator or name.split() != [name] or name in policy:
            sys.exit(f"{policy_path}:{number}: expected a unique crate name followed by ':'")
        policy[name] = set(dependencies.split())
        current_crate = name

    errors = []
    for name in sorted(graph.keys() | policy.keys()):
        if name not in policy:
            errors.append(f"{name}: crate missing from the dependency policy")
        elif name not in graph:
            errors.append(f"{name}: crate no longer in the Cargo workspace")
        else:
            actual = set(graph[name])
            for dependency in sorted(actual - policy[name]):
                errors.append(f"{name}: unapproved direct dependency on {dependency}")
            for dependency in sorted(policy[name] - actual):
                errors.append(f"{name}: remove stale dependency on {dependency} from the policy")

    if errors:
        sys.exit(f"Rust workspace dependencies differ from {policy_path}:\n" + "\n".join(errors))
    stamp_path.write_text("ok\n", encoding="utf-8")


if __name__ == "__main__":
    main(*map(Path, sys.argv[1:]))
