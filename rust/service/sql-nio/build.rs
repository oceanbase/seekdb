// Copyright (c) 2026 OceanBase.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::{Path, PathBuf};
use std::{env, fs};

fn main() {
    let paths: Vec<_> = env::args_os().skip(1).map(PathBuf::from).collect();
    match paths.as_slice() {
        [definitions, mysql_codes, generated] => generate(definitions, mysql_codes, generated),
        [] => generate_for_cargo(),
        _ => panic!("expected error definitions, MySQL codes and the output path"),
    }
}

fn generate_for_cargo() {
    let out_dir = env::var_os("OUT_DIR").unwrap();
    let root = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../../../src/share");
    let definitions = root.join("ob_errno.def");
    let mysql_codes = root.join("mysql_errno.h");
    let generated = PathBuf::from(out_dir).join("wire_diagnostics.rs");
    println!("cargo:rerun-if-changed={}", definitions.display());
    println!("cargo:rerun-if-changed={}", mysql_codes.display());
    generate(&definitions, &mysql_codes, &generated);
    println!(
        "cargo:rustc-env=SQL_WIRE_DIAGNOSTICS={}",
        generated.display()
    );
}

fn generate(definitions: &Path, mysql_codes: &Path, output: &Path) {
    let mysql_codes = fs::read_to_string(mysql_codes).unwrap();
    let mut numbers: BTreeMap<&str, i32> = mysql_codes
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            (words.next()? == "#define").then_some(())?;
            Some((words.next()?, words.next()?.parse().ok()?))
        })
        .collect();
    let definitions = fs::read_to_string(definitions).unwrap();
    let mut by_name = BTreeMap::new();
    for (line_number, line) in definitions.lines().enumerate() {
        if !line.starts_with("DEFINE_ERROR") {
            continue;
        }
        let (_, tuple) = line
            .split_once('(')
            .expect("error definition starts with a tuple");
        let mut parts = tuple.splitn(4, ',').map(str::trim);
        let name = parts.next().unwrap();
        let number: i32 = parts.next().unwrap().parse().unwrap();
        let mysql = parts.next().unwrap();
        let (state, after_state) = literal(parts.next().unwrap());
        let (message, _) = literal(
            after_state
                .trim_start()
                .strip_prefix(',')
                .unwrap()
                .trim_start(),
        );
        assert!(
            state.is_empty() || state.len() == 5 && state.is_ascii(),
            "line {}",
            line_number + 1
        );
        // The shared generator keeps the last definition of a repeated name.
        numbers.insert(name, number);
        by_name.insert(name, (number, mysql, state, message));
    }

    let mut errors = BTreeMap::new();
    for (name, (number, mysql, state, message)) in by_name {
        assert!(
            errors
                .insert(number, (name, mysql, state, message))
                .is_none(),
            "duplicate error number {number}"
        );
    }

    let mut rust = String::from("#[allow(dead_code)]\nmod codes {\n");
    for (&number, (name, _, _, _)) in &errors {
        writeln!(rust, "    pub(super) const {name}: i32 = {number};").unwrap();
    }
    rust.push_str(
        "}\n\npub(super) fn lookup(code: i32) -> Option<WireDiagnostic> {\n    match code {\n",
    );
    for (code, (name, mysql, state, message)) in errors {
        let mysql = mysql
            .parse::<i32>()
            .ok()
            .or_else(|| numbers.get(mysql).copied())
            .unwrap_or_else(|| panic!("missing MySQL code {mysql} for {name}"));
        let number = if mysql < 0 {
            code.unsigned_abs()
        } else {
            mysql as u32
        };
        assert!(
            u16::try_from(number).is_ok(),
            "wire error number out of range for {name}"
        );
        let state = if state.is_empty() { "HY000" } else { &state };
        writeln!(rust, "        {code} => Some(WireDiagnostic {{ number: {number}, state: b{state:?}, message: {message:?}.as_bytes() }}),").unwrap();
    }
    rust.push_str("        _ => None,\n    }\n}\n");
    fs::write(output, rust).unwrap();
}

fn literal(input: &str) -> (String, &str) {
    let input = input.strip_prefix('"').expect("expected diagnostic string");
    let mut decoded = String::new();
    let mut chars = input.char_indices();
    while let Some((offset, ch)) = chars.next() {
        if ch == '"' {
            return (decoded, &input[offset + 1..]);
        }
        let ch = if ch == '\\' {
            match chars
                .next()
                .map(|(_, escape)| escape)
                .expect("unterminated escape")
            {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                escaped @ ('"' | '\'' | '\\' | '?') => escaped,
                escaped => panic!("unknown diagnostic escape {escaped:?}"),
            }
        } else {
            ch
        };
        decoded.push(ch);
    }
    panic!("unterminated diagnostic string");
}
