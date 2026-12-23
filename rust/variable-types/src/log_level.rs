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


use crate::{Key, SessionSettings, Value};

// PostgreSQL server log order differs from client_min_messages for LOG.
fn rank(level: &str) -> Option<usize> {
    const LEVELS: &[&str] = &[
        "debug5", "debug4", "debug3", "debug2", "debug1", "info",
        "notice", "warning", "error", "log", "fatal", "panic",
    ];
    let level = if level.eq_ignore_ascii_case("debug") { "debug2" } else { level };
    LEVELS.iter().position(|name| name.eq_ignore_ascii_case(level))
}

pub(crate) fn parse(text: &str) -> Result<String, String> {
    const PROCESSES: &[&str] = &[
        "archiver", "autovacuum", "backend", "bgworker", "bgwriter", "checkpointer",
        "ioworker", "postmaster", "slotsyncworker", "startup", "syslogger",
        "walreceiver", "walsender", "walsummarizer", "walwriter",
    ];
    let mut default = None;
    let mut overrides = Vec::new();
    for item in text.split(',').map(str::trim) {
        let item = item.strip_prefix('"').and_then(|s| s.strip_suffix('"')).unwrap_or(item);
        if item.is_empty() || item.contains(['"', ' ', '\t', '\n']) {
            return Err("List syntax is invalid.".into());
        }
        if let Some((process, level)) = item.split_once(':') {
            if rank(level).is_none() {
                return Err(format!(r#"Unrecognized log level for process type "{process}": "{level}"."#));
            }
            let Some(index) = PROCESSES.iter().position(|name| name.eq_ignore_ascii_case(process)) else {
                return Err(format!(r#"Unrecognized process type "{process}"."#));
            };
            if overrides.iter().any(|&(key, _)| key == index) {
                return Err(format!(r#"Redundant log level specification for process type "{process}"."#));
            }
            overrides.push((index, item));
        } else if default.replace(item).is_some() {
            return Err("Redundant specification of default log level.".into());
        } else if rank(item).is_none() {
            return Err(format!(r#"Unrecognized log level: "{item}"."#));
        }
    }
    let mut result = default.ok_or("Default log level was not defined.")?.to_owned();
    overrides.sort_unstable_by_key(|&(_, item)| item);
    for (_, item) in overrides {
        result.push_str(", ");
        result.push_str(item);
    }
    Ok(result)
}

impl SessionSettings {
    pub fn log_backend_message(&self, severity: &str) -> bool {
        let Some(Value::Text(value)) = self.get(Key::LogMinMessages) else { return true };
        let mut entries = value.split(", ");
        let default = entries.next().unwrap_or("warning");
        let threshold = entries.find_map(|item| {
            let (process, level) = item.split_once(':')?;
            process.eq_ignore_ascii_case("backend").then_some(level)
        }).unwrap_or(default);
        match (rank(severity), rank(threshold)) {
            (Some(level), Some(minimum)) => level >= minimum,
            _ => true,
        }
    }
}
