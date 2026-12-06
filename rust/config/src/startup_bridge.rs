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

use crate::startup::{self, Action, ServerRole};

#[cxx::bridge(namespace = "oceanbase::config")]
mod ffi {
    enum LaunchAction {
        Start,
        Help,
        Version,
        Error,
    }

    struct LaunchSetting {
        name: String,
        value: String,
    }

    struct LaunchOptions {
        action: LaunchAction,
        error: String,
        port: u16,
        foreground: bool,
        ipv6: bool,
        embedded: bool,
        initialize: bool,
        base_dir: Vec<u8>,
        data_dir: Vec<u8>,
        redo_dir: Vec<u8>,
        log_level: String,
        log_level_specified: bool,
        role: String,
        parameters: Vec<LaunchSetting>,
        variables: Vec<LaunchSetting>,
    }

    extern "Rust" {
        fn read_launch_options() -> LaunchOptions;
        fn configure_startup_storage_paths(data: &[u8], redo: &[u8]) -> String;
    }
}

fn configure_startup_storage_paths(data: &[u8], redo: &[u8]) -> String {
    let (Ok(data), Ok(redo)) = (std::str::from_utf8(data), std::str::from_utf8(redo)) else {
        return "storage directories must be UTF-8".into();
    };
    startup::configure_storage_paths(std::path::Path::new(data), std::path::Path::new(redo))
        .err()
        .map_or_else(String::new, |error| error.to_string())
}

fn read_launch_options() -> ffi::LaunchOptions {
    use ffi::{LaunchAction, LaunchOptions, LaunchSetting};

    let arguments = startup::parse(std::env::args_os().skip(1));
    let (action, error, options) = match arguments {
        Ok(Action::Start(options)) => (LaunchAction::Start, String::new(), options),
        Ok(Action::Help) => (LaunchAction::Help, String::new(), Default::default()),
        Ok(Action::Version) => (LaunchAction::Version, String::new(), Default::default()),
        Err(error) => (LaunchAction::Error, error.to_string(), Default::default()),
    };
    let settings = |pairs: Vec<(String, String)>| {
        pairs
            .into_iter()
            .map(|(name, value)| LaunchSetting { name, value })
            .collect()
    };
    LaunchOptions {
        action,
        error,
        port: options.port.map_or(0, std::num::NonZeroU16::get),
        foreground: options.foreground,
        ipv6: options.ipv6,
        embedded: options.embedded,
        initialize: options.initialize,
        base_dir: options.base_dir.into_os_string().into_encoded_bytes(),
        data_dir: options.data_dir.into_os_string().into_encoded_bytes(),
        redo_dir: options.redo_dir.into_os_string().into_encoded_bytes(),
        log_level_specified: options.log_level.is_some(),
        log_level: options.log_level.unwrap_or_default(),
        role: match options.role {
            Some(ServerRole::Primary) => "PRIMARY",
            Some(ServerRole::Standby) => "STANDBY",
            None => "",
        }
        .to_owned(),
        parameters: settings(options.parameters),
        variables: settings(options.variables),
    }
}
