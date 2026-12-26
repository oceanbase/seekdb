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

use std::path::PathBuf;
use std::{env, io};
use variables::{instance::Values, Key, Settings};

const REVISION: &str = match option_env!("BUILD_REVISION") {
    Some(revision) => revision,
    None => "1-unknown",
};
const COPYRIGHT: &str = "Copyright (c) 2011-present OceanBase Inc.";

// Register startup options explicitly so adding a SQL variable does not expose a flag.
const STARTUP_SETTINGS: &[(Key, &str)] = &[
    (Key::DataDirectory, "data directory for the instance"),
    (Key::Ipv6, "listen on IPv6 only (default IPv4)"),
    (
        Key::MaintenanceIntervalMs,
        "storage maintenance interval in milliseconds",
    ),
    (
        Key::MaintenanceWorkers,
        "number of storage maintenance workers",
    ),
    (
        Key::MaxSyslogFileCount,
        "maximum number of server log files",
    ),
    (
        Key::MaxSyslogFileSize,
        "maximum server log file size in bytes",
    ),
    (Key::StatementTimeout, "statement timeout in milliseconds"),
    (Key::LockTimeout, "lock timeout in milliseconds"),
    (Key::TransactionTimeout, "transaction timeout in milliseconds"),
    (Key::Port, "PostgreSQL port"),
    (Key::SyslogLevel, "server log level"),
    (Key::TransactionIsolation, "transaction isolation level"),
    (
        Key::TransactionReadOnly,
        "start transactions in read-only mode",
    ),
];

pub(crate) struct StartupOptions {
    pub(crate) base_dir: Option<PathBuf>,
    pub(crate) values: Values,
    pub(crate) recovery: Option<PathBuf>,
}

/// Handle informational requests before opening the configuration or locking an instance.
pub(crate) fn startup_options() -> io::Result<Option<StartupOptions>> {
    let product_version = option_env!("PACKAGE_VERSION")
        .filter(|version| !version.is_empty())
        .unwrap_or(env!("CARGO_PKG_VERSION"));
    eprintln!("Starting seekdb (OceanBase seekdb {product_version}) source revision {REVISION}.");
    let mut base_dir = None;
    let mut recovery = None;
    let mut values = Values::new();
    let mut help = false;
    let mut version = false;
    let mut args = env::args_os().skip(1);
    while let Some(argument) = args.next() {
        let argument = argument.to_str().ok_or_else(usage)?;
        match argument {
            "--help" => help = true,
            "--version" => version = true,
            _ if argument.starts_with("--") => {
                let option = &argument[2..];
                let (name, value) = match option.split_once('=') {
                    None if option == "ipv6" => (option, "true".to_owned()),
                    Some((name, value)) => (name, value.to_owned()),
                    None => (
                        option,
                        args.next()
                            .and_then(|v| v.into_string().ok())
                            .ok_or_else(usage)?,
                    ),
                };
                if name == "base-dir" || name == "recovery" {
                    let path = if name == "base-dir" { &mut base_dir } else { &mut recovery };
                    if value.trim().is_empty()
                        || path.is_some()
                        || (!option.contains('=') && value.starts_with('-'))
                    {
                        return Err(usage());
                    }
                    *path = Some(PathBuf::from(value));
                    continue;
                }
                let key = Key::named(name.replace('-', "_").as_bytes())
                    .filter(|key| STARTUP_SETTINGS.iter().any(|(option, _)| option == key))
                    .ok_or_else(usage)?;
                if values.insert(key, value).is_some() {
                    return Err(io::Error::other(format!("duplicate option --{name}")));
                }
            }
            _ => {
                let flags = argument
                    .strip_prefix('-')
                    .filter(|s| !s.is_empty())
                    .ok_or_else(usage)?;
                for flag in flags.chars() {
                    match flag {
                        'h' => help = true,
                        'V' => version = true,
                        _ => return Err(usage()),
                    }
                }
            }
        }
    }
    if !help && !version {
        return Ok(Some(StartupOptions { base_dir, values, recovery }));
    }

    let path = env::current_exe()?;
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if help {
        print_help(&name);
    } else {
        print_version(&name, product_version);
    }
    Ok(None)
}

fn usage() -> io::Error {
    io::Error::other("usage: seekdb [--base-dir PATH] [--port PORT] [--ipv6] [--data-directory PATH] [--recovery FILE] [--help] [--version]")
}

fn print_version(name: &str, version: &str) {
    eprintln!("{name} (OceanBase seekdb {version})\n");
    eprintln!("REVISION: {REVISION}");
    eprintln!(
        "BUILD_BRANCH: {}",
        option_env!("BUILD_BRANCH").unwrap_or("unknown")
    );
    eprintln!(
        "BUILD_TIME: {}",
        option_env!("BUILD_TIME").unwrap_or("unknown")
    );
    eprintln!(
        "BUILD_FLAGS: {}",
        option_env!("BUILD_FLAGS").unwrap_or("unknown")
    );
    eprintln!(
        "BUILD_INFO: {}\n",
        option_env!("BUILD_INFO").unwrap_or("unknown")
    );
    eprintln!("{COPYRIGHT}\n");
}

fn print_help(name: &str) {
    eprintln!("{COPYRIGHT}\n");
    eprintln!("Usage: {name} [OPTIONS]\n");
    eprintln!("Options:");
    eprintln!(
        "  {:<36}instance root (default current directory)",
        "--base-dir <path>"
    );
    eprintln!("  {:<36}physical recovery or replication job", "--recovery <json-file>");
    let defaults = Settings::default();
    for key in Key::all() {
        if key.context() == "internal" { continue; }
        if key == Key::Ipv6 {
            eprintln!("  {:<36}listen on IPv6 only (default IPv4)", "--ipv6");
            continue;
        }
        let description = key.description();
        let option = format!("--{} <value>", key.name().replace('_', "-"));
        eprintln!(
            "  {option:<36}{description} (default {})",
            defaults.get(key)
        );
    }
    eprintln!("  {:<36}show version message and exit", "--version, -V");
    eprintln!("  {:<36}show this message and exit\n", "--help, -h");
}
