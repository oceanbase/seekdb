"""Select existing Rust integration targets and pgtest cases for local feedback."""

from __future__ import annotations

import argparse
from collections import defaultdict
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass, field
from functools import lru_cache
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
PG = ROOT / "tests/pgtest"

# Local hints, never CI filters. The first matching rule for each path contributes
# cases by suite, name or script text. Unclassified server changes run all cases.
COPY = r"(sql/src/(copy_files|session/copy)|server/src/postgres/copy)"
STORAGE = (
    r"(transaction|wal|memtable|engine|kv|kv-api|storage|file-io|"
    r"catalog-storage|row-store|row-format|storage-row)/"
)
RULES = (
    (r"sql/src/session/savepoint", r"^transaction\.|savepoint|rollback to|subtransaction"),
    (r"sql/src/session/(cursor|portal|prepared)", r"cursor|portal|prepare|current of|fetch "),
    (r"sql/src/session/(authorization|ddl/(role|grant))", r"grant|revoke|privilege|owner|role|acl"),
    (r"sql/src/session/trigger", r"trigger"),
    # COPY can also name an alias, a table or a PL/pgSQL variable.
    (COPY, r"(?m)(?:^|;)\s*(?:--(?:eval|send|send_eval)\s+)?copy\b(?!\s*[:=])"),
    (r"(variables|variable-types)/|sql/src/(settings|session/environment)",
     r"^settings\.|setting|current_setting|set_config|reset |set local|input"),
    (r"plpgsql/", r"plpgsql|pl/pgsql"),
    (r"json/", r"json"),
    (r"xml-parser/", r"xml"),
    (r"fulltext/", r"tsvector|tsquery|ts_rank|fulltext"),
    (r"catalog/src/(index_keys|integrity|opclass)", r"^index\.|index|primary key|unique|constraint"),
    (r"catalog/src/resolve/deparse", r"^catalog\.|pg_get_|view|explain|deparse"),
    (r"binding/src/(sources|namespace|cte)", r"join|lateral|with |alias|from\s*\(|scope|binding|json_table"),
    (r"(binding|query|rewrite)/", r"^(dml|catalog)\.|operator|predicate|cast|overload|view|function"),
    (r"(optimizer|physical-plan|plan-builder)/|sql/src/session/explain",
     r"^index\.|physical_|explain|join |lateral|group by|order by|partition by"),
    (r"(catalog|catalog-types|ddl)/|sql/src/session/ddl",
     r"^(ddl|catalog|concurrency|index|recovery)\.|alter |create (unique )?index"),
    (STORAGE + r"|sql/src/rows/",
     r"^(transaction|recovery|concurrency|index)\.|--(kill|shutdown|start)|savepoint|rollback"),
)

# Some checks need wire messages or deliberately interrupted clients.
DRIVERS = {
    "postgres_copy": COPY,
    "native_server": r"server/src/|sql/src/session/(authorization|prepared)",
    "allocation_crash": STORAGE,
}


def output(*args):
    return os.fsdecode(subprocess.check_output(args, cwd=ROOT))


def changes(revision):
    base = output("git", "rev-parse", "--verify", "--end-of-options", revision + "^{commit}").strip()
    tracked = output("git", "diff", "--no-ext-diff", "--no-renames", "--name-only", "-z", base, "--")
    new = output("git", "ls-files", "--others", "--exclude-standard", "-z")
    return sorted(set((tracked + new).split("\0")) - {""})


def consumers(initial, reverse):
    seen = set(initial)
    pending = list(seen)
    while pending:
        for name in reverse[pending.pop()] - seen:
            seen.add(name)
            pending.append(name)
    return seen


@lru_cache(maxsize=1)
def workspace():
    data = json.loads(output("cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"))
    crates = {}
    reverse = defaultdict(set)
    dev = defaultdict(set)
    tested = set()
    for pkg in data["packages"]:
        name = pkg["name"]
        directory = Path(pkg["manifest_path"]).parent.relative_to(ROOT)
        crates[directory.as_posix()] = name
        if any("test" in target["kind"] for target in pkg["targets"]):
            tested.add(name)
        for dep in pkg["dependencies"]:
            if dep.get("path"):
                edges = dev if dep["kind"] == "dev" else reverse
                edges[dep["name"]].add(name)
    return crates, reverse, dev, tested


@dataclass
class Selection:
    packages: set[str] = field(default_factory=set)
    drivers: set[str] = field(default_factory=set)
    files: set[str] = field(default_factory=set)
    hints: set[str] = field(default_factory=set)
    full: set[str] = field(default_factory=set)


def select(paths):
    plan = Selection()
    for path in paths:
        if path.endswith(".md"):
            continue
        if path.startswith("tests/pgtest/"):
            if path.endswith(".go"):
                raise ValueError(f"{path}: run the Go protocol test against a local database separately")
            plan.files.add(path)
            continue
        if path.startswith("tests/recovery/"):
            driver = Path(path).stem
            if driver not in DRIVERS or path != f"tests/recovery/{driver}.py":
                raise ValueError(f"{path}: run the affected recovery driver directly")
            # Both other drivers import the server fixture.
            plan.drivers.update(DRIVERS if driver == "native_server" else [driver])
            continue

        crates, reverse, dev, tested = workspace()
        directory = "/".join(path.split("/")[:2])
        crate = crates.get(directory)
        if not crate and path.startswith("rust/"):
            raise ValueError(f"{path}: outside the product workspace. Verify its consumer directly.")
        if not crate or path.endswith("/Cargo.toml"):
            plan.packages.update(tested)
            plan.full.add(path)
            continue
        if path.startswith(directory + "/tests/"):
            if crate not in tested:
                raise ValueError(f"{crate}: no external Cargo test target was found")
            plan.packages.add(crate)
            continue

        # A dev-dependency affects the immediate consumer's tests, not its library.
        affected = consumers([crate], reverse)
        targets = tested.intersection(affected.union(*(dev[p] for p in affected)))
        plan.packages.update(targets)
        if "server" not in affected:
            if not targets:
                raise ValueError(f"{crate}: no downstream integration target. Verify its public consumer directly.")
            continue
        module = path[len("rust/"):]
        plan.drivers.update(name for name, pattern in DRIVERS.items() if re.match(pattern, module))
        for prefix, pattern in RULES:
            if re.match(prefix, module):
                plan.hints.add(pattern)
                break
        else:
            plan.full.add(path)
    return plan


def case_file(name):
    parent, _, leaf = name.rpartition("/")
    suite, sep, stem = leaf.partition(".")
    if not sep:
        suite, stem = "", leaf
    return PG / "cases" / parent / suite / "t" / (stem + ".test")


def scripts(paths):
    # Reading thousands of small files serially is expensive on shared filesystems.
    def read(path):
        return path, path.read_text(encoding="utf-8", errors="replace")

    with ThreadPoolExecutor(max_workers=8) as pool:
        yield from pool.map(read, paths)


def pg_cases(names, plan):
    """Use the runner's inventory. Follow static --source references back to their readers."""
    if plan.full:
        return names
    by_file = {case_file(name): name for name in names}
    selected, includes = set(), set()
    for path in plan.files:
        source = ROOT / path
        if path.startswith("tests/pgtest/include/") and source.suffix == ".inc":
            includes.add(source)
            continue
        if source.suffix == ".result" and source.parent.name == "r":
            source = source.parent.parent / "t" / (source.stem + ".test")
        if source not in by_file:
            plan.full.add(path)
            return names
        selected.add(by_file[source])
    if not plan.hints and not includes:
        return selected

    readers = defaultdict(set)
    patterns = {hint: re.compile(hint, re.IGNORECASE) for hint in plan.hints}
    matched = set()
    referenced = set(includes)
    sources = re.compile(r"(?:^|;)[ \t]*(?:--)?source[ \t]+([^\r\n]+)", re.MULTILINE | re.IGNORECASE)
    for path, text in scripts([*by_file, *PG.joinpath("include").rglob("*.inc")]):
        for ref in sources.findall(text):
            ref = ref.strip()
            # Leave quoting, interpolation, comments and custom paths to the Go runner.
            if not re.fullmatch(r"(include|scratch)/[\w/-]+\.inc", ref):
                plan.full.add(f"non-literal source in {path.relative_to(ROOT)}")
                return names
            readers[PG / ref].add(path)
        name = by_file.get(path, "")
        if plan.hints and name.startswith("basic."):
            selected.add(name)
        for hint, pattern in patterns.items():
            if pattern.search(name) or pattern.search(text):
                matched.add(hint)
                referenced.add(path)
    if plan.hints - matched or any(by_file.keys().isdisjoint(consumers([inc], readers)) for inc in includes):
        plan.full.add("unmatched rule or include")
        return names
    selected.update(by_file[path] for path in consumers(referenced, readers) if path in by_file)
    return selected


def main():
    parser = argparse.ArgumentParser(prog="build.py test", description=__doc__)
    parser.add_argument("paths", nargs="*", help="repository-relative files instead of Git changes")
    parser.add_argument("--since", metavar="REV", help="compare REV (default HEAD) to the working tree")
    parser.add_argument("--list", action="store_true", help="print the plan without running tests")
    parser.add_argument("--offline", action="store_true", help="use cached Cargo and Go dependencies")
    parser.add_argument("--pgtest", type=Path, help="prebuilt sqltest binary (default: go run)")
    parser.add_argument("--seekdb", type=Path, help="rebuilt server for pgtest and recovery scripts")
    parser.add_argument("--run-dir", type=Path, help="parent directory for pgtest instances")
    parser.add_argument("--case-timeout", help="override pgtest's per-attempt timeout, e.g. 30m")
    parser.add_argument("-j", type=int, default=1, help="pgtest workers")
    args = parser.parse_args()
    if args.paths and args.since:
        parser.error("choose explicit paths or --since")
    if args.j < 1:
        parser.error("-j must be positive")
    if args.offline:
        os.environ.update(CARGO_NET_OFFLINE="true", GOPROXY="off", GOTOOLCHAIN="local")
    paths = []
    for arg in args.paths:
        path = Path(arg)
        if path.is_absolute() or ".." in path.parts or not (ROOT / path).is_file():
            parser.error(f"expected a repository-relative file: {arg}")
        paths.append(path.as_posix())
    paths = paths or changes(args.since or "HEAD")
    if not paths or all(p.endswith(".md") for p in paths):
        print("No code changes detected. No tests run.", file=sys.stderr)
        return 0
    plan = select(paths)
    if args.pgtest:
        runner = [str(args.pgtest.resolve())]
    else:
        runner = ["go", "-C", str(ROOT / "tools/sqltest"), "run", "."]
    runner += ["--test-root", str(PG)]
    if args.case_timeout is not None:
        runner.extend(["--case-timeout", args.case_timeout])
    cases = set()
    if plan.hints or plan.files or plan.full:
        names = set(output(*runner, "--list-cases").splitlines())
        if not names:
            parser.error("pgtest discovered no cases")
        cases = pg_cases(names, plan)
        print(f"pgtest: {len(cases)}/{len(names)} cases", file=sys.stderr)
        if plan.full:
            print(f"Full pgtest selection due to {sorted(plan.full)[0]}", file=sys.stderr)
    if args.list:
        for package in sorted(plan.packages):
            print("cargo", package)
        for driver in sorted(plan.drivers):
            print("recovery", driver)
        for case in sorted(cases):
            print("pgtest", case)
        return 0
    if (plan.drivers or cases) and (not args.seekdb or not args.seekdb.is_file()):
        parser.error("provide --seekdb with the rebuilt server or use --list")
    if args.run_dir and (cases or plan.drivers):
        args.run_dir = args.run_dir.resolve()
        args.run_dir.mkdir(exist_ok=True, parents=True)
    run(args, plan, runner, cases)
    return 0


def run(args, plan, runner, cases):
    if plan.packages:
        flags = [arg for name in sorted(plan.packages) for arg in ("-p", name)]
        subprocess.run(["cargo", "test", "--locked", *flags, "--test", "*"], cwd=ROOT, check=True)
    for driver in sorted(plan.drivers):
        script = ROOT / "tests/recovery" / (driver + ".py")
        env = os.environ.copy()
        env.pop("PYTHONOPTIMIZE", None)  # The recovery scripts use executable assertions.
        if args.run_dir:
            env["TMPDIR"] = str(args.run_dir)
        subprocess.run([sys.executable, "-B", str(script), str(args.seekdb.resolve())], cwd=ROOT, env=env, check=True)
    if cases:
        if args.run_dir:
            runner.extend(["--run-dir", str(args.run_dir)])
        with tempfile.TemporaryDirectory() as directory:
            manifest = Path(directory).resolve() / "cases.txt"
            manifest.write_text("".join(case + "\n" for case in sorted(cases)), encoding="utf-8")
            subprocess.run([*runner, "--seekdb", str(args.seekdb.resolve()), "-j", str(args.j),
                            "--case-list", str(manifest)], cwd=ROOT, check=True)


if __name__ == "__main__":
    try:
        sys.exit(main())
    except subprocess.CalledProcessError as error:
        sys.exit(error.returncode)
    except (OSError, ValueError) as error:
        sys.exit(str(error))
