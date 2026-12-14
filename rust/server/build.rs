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

mod architecture;

use std::env;
use std::path::Path;
use std::process::Command;
use std::time::SystemTime;

use chrono::{DateTime, Utc};

fn main() {
    let root = Path::new("../..");
    let workspace = refpact::Workspace::options(root)
        .reading_dependencies()
        .load()
        .unwrap_or_else(|error| panic!("Cannot check workspace boundaries: {error}"));

    println!("cargo::rerun-if-changed=../../Cargo.toml");
    println!("cargo::rerun-if-changed=../../Cargo.lock");
    for member in workspace.members() {
        println!("cargo::rerun-if-changed=../../{}/Cargo.toml", member.dir);
        println!("cargo::rerun-if-changed=../../{}/src", member.dir);
    }
    architecture::check(&workspace);
    build_metadata(root);
}

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    let text = String::from_utf8(output.stdout).ok()?;
    output.status.success().then(|| text.trim().to_owned())
}

fn git_version(root: &Path) -> (String, String) {
    if !root.join(".git").exists() {
        return ("unknown".into(), "unknown".into());
    }
    let reference = git(&["symbolic-ref", "-q", "HEAD"]);
    // A linked worktree has its own HEAD but shares branch refs with the main checkout.
    for name in ["HEAD", "logs/HEAD", "packed-refs"]
        .into_iter()
        .chain(reference.as_deref())
    {
        if let Some(path) = git(&["rev-parse", "--git-path", name]) {
            if Path::new(&path).exists() {
                println!("cargo::rerun-if-changed={path}");
            }
        }
    }
    let Some(revision) = git(&["rev-parse", "--verify", "HEAD"]) else {
        return ("unknown".into(), "unknown".into());
    };
    let branch = reference
        .as_deref()
        .and_then(|name| name.strip_prefix("refs/heads/"))
        .unwrap_or("HEAD");
    (revision, branch.to_owned())
}

fn build_metadata(root: &Path) {
    let config = root.join("bazel/compile_config.bzl");
    println!("cargo::rerun-if-changed={}", config.display());
    let source = std::fs::read_to_string(config).expect("read project version");
    let version = source
        .lines()
        .filter_map(|line| line.split_once('='))
        .find(|(name, _)| name.trim() == "VERSION")
        .and_then(|(_, value)| value.trim().strip_prefix('"')?.strip_suffix('"'))
        .expect("missing VERSION in bazel/compile_config.bzl");
    let (revision, branch) = git_version(root);
    println!("cargo::rerun-if-env-changed=SOURCE_DATE_EPOCH");
    let time = match env::var("SOURCE_DATE_EPOCH") {
        Ok(seconds) => seconds
            .parse()
            .ok()
            .and_then(|n| DateTime::from_timestamp(n, 0))
            .expect("invalid SOURCE_DATE_EPOCH"),
        Err(_) => DateTime::<Utc>::from(SystemTime::now()),
    };
    let flags = match (
        env::var("OPT_LEVEL").as_deref(),
        env::var("DEBUG").as_deref(),
    ) {
        (Ok("0"), _) => "Debug",
        (_, Ok("true")) => "RelWithDebInfo",
        _ => "Release",
    };
    println!("cargo::rustc-env=PRODUCT_VERSION={version}");
    println!("cargo::rustc-env=BUILD_REVISION=1-{revision}");
    println!("cargo::rustc-env=BUILD_BRANCH={branch}");
    println!("cargo::rustc-env=BUILD_TIME={}", time.format("%b %e %Y %T"));
    println!("cargo::rustc-env=BUILD_FLAGS={flags}");
    println!(
        "cargo::rustc-env=BUILD_INFO={}",
        env::var("TARGET").unwrap()
    );
}
