#!/usr/bin/env python3
# Copyright (c) 2026 OceanBase. SPDX-License-Identifier: Apache-2.0
"""Refresh the Rust variable catalog from the repository's variable declarations."""

import argparse
import json
import re
from pathlib import Path

import yaml

CRATE = Path(__file__).resolve().parent
SOURCE = CRATE.parents[2] / "src/share/system_variable/ob_system_variable_init.json"
PARAMETERS = CRATE / "parameters.yaml"
OUTPUT = CRATE / "src/variable_catalog.rs"
# Native definitions take precedence because these variables already affect runtime.
NATIVE = {
    "port", "listen_address", "autocommit", "transaction_isolation",
    "transaction_read_only", "maintenance_interval_ms", "sql_mode", "time_zone",
    "ob_query_timeout", "last_insert_id", "version", "version_comment",
}


FIELDS = ("name", "type", "default", "range", "section", "edit_level", "description", "checker")


def quoted(value):
    escapes = {"\\": "\\\\", '"': '\\"', "\n": "\\n", "\r": "\\r", "\t": "\\t", "\0": "\\0"}
    return '"' + "".join(escapes.get(ch, ch if ch.isprintable()
                                  else "\\u{%x}" % ord(ch)) for ch in value) + '"'


def parameters(path):
    result = yaml.load(path.read_text(encoding="utf-8"), Loader=yaml.BaseLoader)
    names = set()
    required = set(FIELDS) - {"range", "checker"}
    for p in result:
        if not required <= p.keys() or p.keys() - set(FIELDS):
            raise ValueError("invalid parameter fields: " + repr(p))
        name = p["name"]
        if not re.fullmatch(r"[a-z_][a-z_0-9]*", name) or name in names:
            raise ValueError("invalid or duplicate parameter: " + name)
        names.add(name)
        p.setdefault("range", "")
        p.setdefault("checker", "")
        if p["default"] == "@DEFAULT_LOG_LEVEL@":
            p["default"] = "EDIAG"
    return result


def numeric_default(p):
    kind, value = p["type"].replace("_WITH_CHECKER", ""), p["default"].lower()
    if kind == "INT":
        result = int(value)
    else:
        units = ([(unit, 1 << shift) for unit, shift in
                  (("pb", 50), ("tb", 40), ("gb", 30), ("mb", 20), ("kb", 10),
                   ("p", 50), ("t", 40), ("g", 30), ("m", 20), ("k", 10), ("b", 0))]
                 if kind == "CAP" else
                 [("us", 1), ("ms", 1000), ("s", 1000000), ("m", 60000000),
                  ("h", 3600000000), ("d", 86400000000), ("", 1000000)])
        for suffix, multiplier in units:
            if value.endswith(suffix):
                result = int(value[:-len(suffix)] if suffix else value) * multiplier
                break
        else:
            raise ValueError("unsupported default: " + value)
    if not -(1 << 63) <= result < (1 << 63):
        raise ValueError("default overflows i64: " + value)
    return result


def rust_string(value):
    return json.dumps(value, ensure_ascii=False)


def bound(entry, name, fallback):
    value = entry.get(name)
    return f"Some({rust_string(value)})" if value else fallback


def kind_and_default(entry):
    kind = entry["data_type"]
    value = entry["default_value"]
    if kind == "bool":
        assert value in ("0", "1")
        return "Kind::Bool", f"Value::Bool({'true' if value == '1' else 'false'})"
    if kind in ("int", "uint"):
        signed = kind == "int"
        minimum = entry.get("min_val") or ("i64::MIN" if signed else "0")
        maximum = entry.get("max_val") or ("i64::MAX" if signed else "u64::MAX")
        if signed:
            return f"Kind::Signed {{ min: {minimum}, max: {maximum} }}", f"Value::Signed({int(value)})"
        return f"Kind::Integer {{ min: {minimum}, max: {maximum} }}", f"Value::Integer({int(value)})"
    if kind == "varchar":
        return "Kind::Text { max_bytes: 65535 }", f"Value::Text(Cow::Borrowed({rust_string(value)}))"
    if kind == "enum":
        names = entry["enum_names"]
        assert 0 <= int(value) < len(names)
        choices = ", ".join(map(rust_string, names))
        return f"Kind::Enum(&[{choices}])", f"Value::Text(Cow::Borrowed({rust_string(names[int(value)])}))"
    if kind == "numeric":
        minimum = bound(entry, "min_val", "None")
        maximum = bound(entry, "max_val", "None")
        return f"Kind::Decimal {{ min: {minimum}, max: {maximum} }}", f"Value::Decimal(Cow::Borrowed({rust_string(value)}))"
    raise ValueError(kind)



def parameter_bounds(entry):
    interval = entry["range"]
    if not interval:
        return "", "", True, True
    interval = re.match(r"^(\[|\()([^,]*),([^\]\)]*)(\]|\))", interval)
    if interval is None:
        raise ValueError(f"invalid interval for {entry['name']}: {entry['range']}")
    left, minimum, maximum, right = interval.groups()
    return minimum.strip(), maximum.strip(), left == "[", right == "]"


def parameter_kind_and_default(entry):
    kind = entry["type"].replace("_WITH_CHECKER", "")
    value = entry["default"]
    minimum, maximum, include_min, include_max = parameter_bounds(entry)
    if kind in ("INT", "CAP", "TIME"):
        def number(text):
            if kind == "CAP" and text.isdecimal():
                text += "B"
            return numeric_default({**entry, "default": text})

        low = number(minimum) + (not include_min) if minimum else None
        high = number(maximum) - (not include_max) if maximum else None
        default = number(value)
        if kind == "INT":
            minimum = low if low is not None else "i64::MIN"
            maximum = high if high is not None else "i64::MAX"
            return f"Kind::Signed {{ min: {minimum}, max: {maximum} }}", f"Value::Signed({default})"
        minimum = low if low is not None else 0
        maximum = high if high is not None else "i64::MAX as u64"
        parser, variant = ("Capacity", "Integer") if kind == "CAP" else ("Duration", "DurationMicros")
        return f"Kind::{parser} {{ min: {minimum}, max: {maximum} }}", f"Value::{variant}({default})"
    if kind == "DBL":
        assert include_min and include_max, entry
        min_expr = f"Some({quoted(minimum)})" if minimum else "None"
        max_expr = f"Some({quoted(maximum)})" if maximum else "None"
        return f"Kind::Decimal {{ min: {min_expr}, max: {max_expr} }}", f"Value::Decimal(Cow::Borrowed({quoted(value)}))"
    if kind == "BOOL":
        assert value.lower() in ("true", "false"), entry
        return "Kind::Bool", f"Value::Bool({value.lower()})"
    if kind in ("STR", "LOG_LEVEL", "MOMENT", "WORK_AREA_POLICY", "MODE"):
        return "Kind::Text { max_bytes: 65535 }", f"Value::Text(Cow::Borrowed({quoted(value)}))"
    raise ValueError(kind)


def parameter_definition(entry):
    name = entry["name"]
    if name == "mysql_port":
        return "Definition::port(Key::MYSQL_PORT)"
    kind, default = parameter_kind_and_default(entry)
    access, restart = {
        "READONLY": ("StartupOnly", "true"),
        "STATIC_EFFECTIVE": ("ReadWrite", "true"),
        "DYNAMIC_EFFECTIVE": ("ReadWrite", "false"),
    }[entry["edit_level"]]
    return f"Definition::parameter(Key({quoted(name)}), {kind}, {default}, Access::{access}, {restart})"

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check", action="store_true", help="check that the Rust catalog is current")
    args = parser.parse_args()
    entries = json.loads(SOURCE.read_text(encoding="utf-8"))
    instance = {entry["name"]: entry for entry in parameters(PARAMETERS)}
    shared = instance.keys() & {name.lower() for name in entries}
    if shared != {"range_optimizer_max_mem_size"}:
        raise ValueError(f"unexpected overlap between parameters and system variables: {shared}")
    definitions = {}
    header = (CRATE / "src/variables.rs").read_text(encoding="utf-8").split("\n\n", 1)[0]
    output = [header, "", "// Generated by import_variables.py.", "#[rustfmt::skip]", "const CATALOG: &[Definition] = &["]
    assert len({name.lower() for name in entries}) == len(entries)
    for raw_name, entry in sorted(entries.items(), key=lambda item: item[0].lower()):
        assert raw_name == entry["name"] and raw_name.isascii()
        name = raw_name.lower()
        if name in NATIVE:
            continue
        flags = {flag.strip().upper() for flag in entry["flags"].split("|")}
        scope = {
            frozenset({"GLOBAL"}): "Global",
            frozenset({"SESSION"}): "Session",
            frozenset({"GLOBAL", "SESSION"}): "GlobalAndSession",
        }[frozenset(flags & {"GLOBAL", "SESSION"})]
        access = "ReadOnly" if "READONLY" in flags else "SessionReadOnly" if "SESSION_READONLY" in flags else "ReadWrite"
        allows_null = bool(flags & {"NULL", "NULLABLE"}) and "_not_null" not in entry.get("on_check_and_convert_func", "")
        kind, default = kind_and_default(entry)
        if name == "range_optimizer_max_mem_size":
            # Keep the existing SQL default and session scope for the shared name.
            kind = "Kind::Capacity { min: 0, max: u64::MAX }"
        definitions[name] = f"Definition::catalog(Key({rust_string(name)}), {kind}, {default}, Scope::{scope}, Access::{access}, {str(allows_null).lower()})"
    for name, entry in instance.items():
        if name not in shared:
            definitions[name] = parameter_definition(entry)
    output.extend(f"    {definition}," for _, definition in sorted(definitions.items()))
    output.extend(["];", ""])
    generated = "\n".join(output)
    if args.check:
        if OUTPUT.read_text(encoding="utf-8") != generated:
            parser.exit(1, "Rust variable catalog is stale. Run import_variables.py.\n")
    else:
        OUTPUT.write_text(generated, encoding="utf-8")


if __name__ == "__main__":
    main()
