// Copyright (c) 2025 OceanBase.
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

//! Command line and filesystem inputs for the standalone process.

use std::ffi::OsString;
use std::io;
use std::num::NonZeroU16;
use std::path::{Path, PathBuf};

use crate::{config, Error};

#[derive(Default)]
pub struct Options {
    pub port: Option<NonZeroU16>,
    pub foreground: bool,
    pub ipv6: bool,
    pub embedded: bool,
    pub initialize: bool,
    pub base_dir: PathBuf,
    pub data_dir: PathBuf,
    pub redo_dir: PathBuf,
    pub log_level: Option<String>,
    pub role: Option<ServerRole>,
    pub parameters: Vec<(String, String)>,
    pub variables: Vec<(String, String)>,
}

#[derive(Clone, Copy)]
pub enum ServerRole {
    Primary,
    Standby,
}

pub enum Action {
    Start(Options),
    Help,
    Version,
}

pub fn parse(arguments: impl IntoIterator<Item = OsString>) -> io::Result<Action> {
    let mut options = Options::default();
    let mut arguments = arguments.into_iter();
    let mut help = false;
    let mut version = false;

    while let Some(argument) = arguments.next() {
        let argument = text(argument)?;
        let (name, inline) =
            if let Some(port) = argument.strip_prefix("-P").filter(|p| !p.is_empty()) {
                ("-P", Some(port))
            } else if let Some((name, value)) = argument.split_once('=') {
                (name, Some(value))
            } else {
                (argument.as_str(), None)
            };
        let mut value = || {
            inline
                .map(|input| Ok(input.to_owned()))
                .or_else(|| arguments.next().map(text))
                .unwrap_or_else(|| Err(invalid(format!("{name} requires a value"))))
        };

        match name {
            "-P" | "--port" => {
                options.port = Some(
                    value()?
                        .parse()
                        .map_err(|_| invalid("port must be between 1 and 65535"))?,
                );
            }
            "--base-dir" => options.base_dir = value()?.into(),
            "--data-dir" => options.data_dir = value()?.into(),
            "--redo-dir" => options.redo_dir = value()?.into(),
            "--log-level" => options.log_level = Some(value()?),
            "--parameter" => options.parameters.push(setting(&value()?)?),
            "--variable" => options.variables.push(setting(&value()?)?),
            "--role" => {
                let role = value()?;
                options.role = Some(if role.eq_ignore_ascii_case("primary") {
                    ServerRole::Primary
                } else if role.eq_ignore_ascii_case("standby") {
                    ServerRole::Standby
                } else {
                    return Err(invalid(format!("unsupported server role {role:?}")));
                });
            }
            "--initialize" | "--nodaemon" | "--use-ipv6" | "-6" | "--embedded" | "--help"
            | "-h" | "--version" | "-V" => {
                if inline.is_some() {
                    return Err(invalid(format!("{name} does not take a value")));
                }
                match name {
                    "--initialize" => options.initialize = true,
                    "--nodaemon" => options.foreground = true,
                    "--use-ipv6" | "-6" => options.ipv6 = true,
                    "--embedded" => options.embedded = true,
                    "--help" | "-h" => help = true,
                    _ => version = true,
                }
            }
            _ => return Err(invalid(format!("unexpected argument {argument:?}"))),
        }
    }
    if help {
        Ok(Action::Help)
    } else if version {
        Ok(Action::Version)
    } else {
        if options.base_dir.as_os_str().is_empty() {
            options.base_dir = PathBuf::from(".");
        }
        options.base_dir = prepare_directory(&options.base_dir)?;
        options.data_dir = prepare_directory(&options.data_dir)?;
        options.redo_dir = prepare_directory(&options.redo_dir)?;
        if options.base_dir == options.data_dir
            || options.base_dir == options.redo_dir
            || (!options.data_dir.as_os_str().is_empty() && options.data_dir == options.redo_dir)
        {
            return Err(invalid("base, data and redo directories must be distinct"));
        }
        Ok(Action::Start(options))
    }
}

fn text(value: OsString) -> io::Result<String> {
    value
        .into_string()
        .map_err(|_| invalid("command line must be UTF-8"))
}

fn setting(input: &str) -> io::Result<(String, String)> {
    let (name, value) = input
        .split_once('=')
        .filter(|(name, _)| !name.is_empty() && !name.starts_with('-'))
        .ok_or_else(|| invalid("expected a setting in key=value form"))?;
    Ok((name.to_owned(), value.to_owned()))
}

fn prepare_directory(path: &Path) -> io::Result<PathBuf> {
    if path.as_os_str().is_empty() {
        return Ok(PathBuf::new());
    }
    let path = if let Ok(remainder) = path.strip_prefix("~") {
        let home = std::env::var_os("HOME").ok_or_else(|| invalid("HOME is unset"))?;
        PathBuf::from(home).join(remainder)
    } else {
        path.to_owned()
    };
    let prepare = || {
        std::fs::create_dir_all(&path)?;
        path.canonicalize()
    };
    prepare().map_err(|error| {
        io::Error::new(
            error.kind(),
            format!("directory {}: {error}", path.display()),
        )
    })
}

/// Apply explicit data and redo paths after loading the existing instance configuration.
pub fn configure_storage_paths(data_override: &Path, redo_override: &Path) -> Result<(), Error> {
    let base = std::env::current_dir().map_err(|error| Error::new(None, error.to_string()))?;
    let install = |name: &str, path: &Path| -> Result<(), Error> {
        let field = || Some(name.to_owned());
        let absolute =
            prepare_directory(path).map_err(|error| Error::new(field(), error.to_string()))?;
        let configured = absolute
            .strip_prefix(&base)
            .ok()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or(&absolute)
            .to_str()
            .ok_or_else(|| Error::new(field(), "directory is not UTF-8"))?;
        config::bootstrap_set(name, configured)
    };

    if !data_override.as_os_str().is_empty() {
        install("data_dir", data_override)?;
    } else if config::data_dir().is_empty() {
        install("data_dir", Path::new("store"))?;
    }
    if !redo_override.as_os_str().is_empty() {
        install("redo_dir", redo_override)?;
    } else if config::redo_dir().is_empty() {
        install("redo_dir", &Path::new(&config::data_dir()).join("redo"))?;
    }
    Ok(())
}

fn invalid(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message.into())
}
