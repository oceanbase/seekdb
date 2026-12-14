"""Compare the Cargo workspace's direct local dependencies with the approved graph."""

import json
from pathlib import Path
import subprocess
import sys


def main():
    root = Path(__file__).resolve().parent
    policy_path = root / "dependencies.txt"
    metadata = subprocess.check_output(
        ["cargo", "metadata", "--format-version=1", "--locked", "--offline", "--no-deps"],
        cwd=root.parent,
    )
    packages = json.loads(metadata)["packages"]
    names = {Path(p["manifest_path"]).parent.resolve(): p["name"] for p in packages}
    graph = {}
    for package in packages:
        edges = set()
        for dep in package["dependencies"]:
            if dep.get("path"):
                name = names.get(Path(dep["path"]).resolve())
                if name:
                    edges.add(f"{dep['kind']}/{name}" if dep["kind"] else name)
        graph[package["name"]] = edges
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
            actual = graph[name]
            for dependency in sorted(actual - policy[name]):
                errors.append(f"{name}: unapproved direct dependency on {dependency}")
            for dependency in sorted(policy[name] - actual):
                errors.append(f"{name}: remove stale dependency on {dependency} from the policy")

    if errors:
        sys.exit(f"Rust workspace dependencies differ from {policy_path}:\n" + "\n".join(errors))


if __name__ == "__main__":
    main()
