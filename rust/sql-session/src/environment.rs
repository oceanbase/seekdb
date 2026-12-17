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

use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingScope {
    Session,
    Local,
}

#[derive(Clone)]
pub(crate) struct SessionEnvironment {
    pub application: Arc<str>,
    pub local_application: Option<Arc<str>>,
    pub search_path: Arc<[String]>,
    pub local_search_path: Option<Arc<[String]>>,
}

impl Default for SessionEnvironment {
    fn default() -> Self {
        Self {
            application: Arc::from(""),
            local_application: None,
            search_path: Self::default_path(),
            local_search_path: None,
        }
    }
}

impl SessionEnvironment {
    pub fn default_path() -> Arc<[String]> {
        Arc::new(["$user".into(), "public".into()])
    }

    pub fn names(&self) -> &[String] {
        self.local_search_path
            .as_deref()
            .unwrap_or(&self.search_path)
    }

    pub fn path_setting(&self) -> String {
        self.names()
            .iter()
            .map(|name| {
                if name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                    && name.bytes().all(|byte| {
                        byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_'
                    })
                {
                    name.clone()
                } else {
                    format!("\"{}\"", name.replace('"', "\"\""))
                }
            })
            .collect::<Vec<_>>()
            .join(", ")
    }

    pub fn setting(&self, name: &str) -> Option<String> {
        if name.eq_ignore_ascii_case("application_name") {
            Some(
                self.local_application
                    .as_deref()
                    .unwrap_or(&self.application)
                    .to_owned(),
            )
        } else if name.eq_ignore_ascii_case("search_path") {
            Some(self.path_setting())
        } else {
            None
        }
    }

    pub fn set_application(&mut self, value: &str, scope: SettingScope) {
        let sanitized: String = value
            .bytes()
            .take(63)
            .map(|byte| {
                if (32..127).contains(&byte) {
                    byte as char
                } else {
                    '?'
                }
            })
            .collect();
        match scope {
            SettingScope::Local => self.local_application = Some(sanitized.into()),
            SettingScope::Session => {
                self.application = sanitized.into();
                self.local_application = None;
            }
        }
    }
}
