"""Additional acceptance rules for the PostgreSQL regression CI schedule."""

import difflib
import re
import shutil
from pathlib import Path


SERVER_FAILURE = re.compile(r'sqlstate="XX\w{3}"|fatal=true|panicked at')


def entries(path: Path, prefix: str = ""):
    names = []
    for number, line in enumerate(path.read_text().splitlines(), 1):
        if not line.strip() or line.startswith("#"):
            continue
        fields = line[len(prefix):].split()
        if not line.startswith(prefix) or not fields or (not prefix and len(fields) != 1):
            raise ValueError(f"{path}:{number}: invalid schedule entry")
        for name in fields:
            if not re.fullmatch(r"[\w.-]+", name) or name in names:
                raise ValueError(f"{path}:{number}: invalid or duplicate test {name}")
            names.append(name)
    return names


class CiSchedule:
    def __init__(self, schedule: Path, upstream: Path, output: Path):
        root = schedule.parent.parent
        self.output = output
        self.names = entries(schedule, "test:")
        self.setup = entries(schedule.with_name("setup.list"))
        if not set(self.setup) < set(self.names):
            raise ValueError("setup.list must be a subset of ci.schedule with at least one required test left")
        self.checks = {name: root / "checks" / (name + ".sql") for name in self.setup}
        for check in self.checks.values():
            if not check.read_bytes().strip():
                raise ValueError(f"empty setup check: {check}")
        if any(output.iterdir()):
            raise ValueError(f"CI requires an empty output directory: {output}")

        # PG19 looks in outputdir/sql and expecteddir/expected first. Keep
        # inputdir pointing at upstream so COPY still reads the original data.
        self.inputs = {}
        self.overrides = {}
        for name in self.names:
            self.overrides[name] = []
            for folder, ext in (("sql", ".sql"), ("expected", ".out")):
                relative = Path(folder) / (name + ext)
                original = upstream / relative
                if not original.is_file():
                    raise ValueError(f"missing upstream file: {original}")
                override = root / "overrides" / relative
                if override.is_file():
                    dest = output / relative
                    dest.parent.mkdir(exist_ok=True)
                    shutil.copyfile(override, dest)
                    self.overrides[name].append(folder)
                    with (output / "overrides.diff").open("ab") as diff:
                        diff.writelines(difflib.diff_bytes(
                            difflib.unified_diff, original.read_bytes().splitlines(True),
                            dest.read_bytes().splitlines(True), f"upstream/{relative}".encode(),
                            f"overrides/{relative}".encode(),
                        ))
                    self.inputs[name, folder] = dest
                else:
                    self.inputs[name, folder] = original

    def setup_complete(self, name, actual):
        # pg_regress uses psql -a. Consume the echo in order, allowing result
        # rows and diagnostics between commands. A repeated last line alone
        # does not prove that the script reached the end.
        sql = self.inputs[name, "sql"].read_bytes()
        with actual.open("rb") as stream:
            echo = (line.rstrip() for line in stream)
            return bool(sql.strip()) and all(
                line.rstrip() in echo for line in sql.splitlines() if line.strip()
            )

    @staticmethod
    def server_errors(run_dir):
        # psql's default output omits SQLSTATE, even for an internal error.
        for path in (run_dir / "seekdb_server.log", run_dir / "log" / "seekdb.log"):
            if path.is_file():
                with path.open(errors="replace") as stream:
                    if any(SERVER_FAILURE.search(line) for line in stream):
                        yield f"fatal or internal server error in {path.name}"

    def check_setup(self, query):
        failed = set()
        for name, check in self.checks.items():
            result = query(check)
            (self.output / (name + ".check.log")).write_text(result.stdout + result.stderr)
            # Each probe must return a true boolean, including on empty input.
            if result.returncode or set(result.stdout.splitlines()) != {"t"}:
                failed.add(name)
        return failed

    def evaluate(self, process, passed, failed, failed_checks):
        errors = []
        results = {row["name"]: row for row in passed + failed}
        failures = {row["name"]: row["category"] for row in failed}
        count = len(self.names)
        if (set(results) != set(self.names) or len(passed + failed) != count
                or re.findall(r"^1\.\.(\d+)$", process.stdout, re.M) != [str(count)]):
            errors.append("pg_regress did not report exactly one result for every scheduled test")
        expected_code = 1 if failed else 0
        if process.returncode != expected_code or re.search(r"^# \(test process ", process.stdout, re.M):
            errors.append(f"pg_regress or psql exited unexpectedly (runner status {process.returncode})")

        cases = []
        for name in self.names:
            setup = name in self.setup
            actual = self.output / "results" / (name + ".out")
            status = "FAIL"
            if name not in results or not actual.is_file() or not actual.stat().st_size:
                errors.append(f"{name}: missing result")
            elif failures.get(name) in ("server_crash_or_disconnect", "internal_error_XX000"):
                errors.append(f"{name}: {failures[name]}")
            elif setup:
                if not self.setup_complete(name, actual):
                    errors.append(f"{name}: incomplete setup output")
                elif name in failed_checks:
                    errors.append(f"{name}: prerequisite check failed (see {name}.check.log)")
                else:
                    status = "PARTIAL" if name in failures else "PASS"
            elif name in failures:
                errors.append(f"{name}: pg_regress reported failure")
            elif actual.read_bytes() != self.inputs[name, "expected"].read_bytes():
                errors.append(f"{name}: output differs from the selected expected file")
            else:
                status = "PASS"
            cases.append(dict(name=name, setup=setup, status=status, overrides=self.overrides[name],
                              duration_ms=results.get(name, {}).get("duration_ms")))
        required = [case for case in cases if not case["setup"]]
        return dict(required=len(required), passed=sum(c["status"] == "PASS" for c in required),
                    cases=cases, errors=errors)


def write_report(path, ci, fatal):
    result = "PASS" if ci["success"] else "FAIL"
    lines = [f"### PostgreSQL regression {result} — {ci['passed']}/{ci['required']} required passed",
             "", "| Case | Role | Overrides | Result | ms |", "|---|---|---|---|---:|"]
    for case in ci["cases"]:
        role = "Setup" if case["setup"] else "Required"
        mode = ", ".join(case["overrides"]) or "none"
        lines.append(f"| {case['name']} | {role} | {mode} | {case['status']} | {case['duration_ms']} |")
    lines.extend(f"\n- {error}" for error in ci["errors"] + fatal)
    path.write_text("\n".join(lines) + "\n")
