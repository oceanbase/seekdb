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

use crate::{environment::SessionEnvironment, SessionChanges, SettingScope, StatementSession};

pub struct SessionState {
    client_id: u32,
    pub(crate) random: std::sync::LazyLock<std::sync::Mutex<crate::RandomStream>>,
    pub(crate) environment: SessionEnvironment,
    before: Option<SessionEnvironment>,
    savepoints: Vec<(Vec<u8>, SessionEnvironment)>,
}

impl SessionState {
    pub fn new(client_id: u32) -> Self {
        Self {
            client_id,
            random: std::sync::LazyLock::new(|| std::sync::Mutex::new(crate::RandomStream::new())),
            environment: SessionEnvironment::default(),
            before: None,
            savepoints: Vec::new(),
        }
    }

    pub fn worker_snapshot(&self) -> Self {
        Self {
            environment: self.environment.clone(),
            ..Self::new(self.client_id)
        }
    }

    pub fn register_backend(&mut self, client_id: u32, application: &str) {
        self.client_id = client_id;
        self.environment
            .set_application(application, SettingScope::Session);
    }

    pub fn client_id(&self) -> u32 {
        self.client_id
    }

    pub fn begin_statement(&self) -> StatementSession<'_> {
        StatementSession::new(self)
    }

    pub fn publish(&mut self, changes: SessionChanges, in_transaction: bool) {
        if let Some(environment) = changes.0 {
            if in_transaction {
                self.remember_before();
            }
            self.environment = environment;
            if !in_transaction {
                self.finish(true);
            }
        }
    }

    pub fn path_names(&self) -> &[String] {
        self.environment.names()
    }

    pub fn path_setting(&self) -> String {
        self.environment.path_setting()
    }

    pub fn set_search_path(
        &mut self,
        names: Vec<String>,
        scope: SettingScope,
        in_transaction: bool,
    ) {
        if in_transaction {
            self.remember_before();
        }
        let path = if names.is_empty() {
            SessionEnvironment::default_path()
        } else {
            names.into()
        };
        match scope {
            SettingScope::Local if in_transaction => {
                self.environment.local_search_path = Some(path)
            }
            SettingScope::Local => (),
            SettingScope::Session => {
                self.environment.search_path = path;
                self.environment.local_search_path = None;
            }
        }
    }

    fn remember_before(&mut self) {
        self.before.get_or_insert_with(|| self.environment.clone());
    }

    pub fn last_savepoint(&self) -> Option<&[u8]> {
        self.savepoints.last().map(|(name, _)| name.as_slice())
    }

    pub fn savepoint(&mut self, name: &[u8]) {
        self.savepoints
            .push((name.into(), self.environment.clone()));
    }

    pub fn rollback_to(&mut self, name: &[u8]) {
        if let Some(index) = self.savepoints.iter().rposition(|(key, _)| key == name) {
            self.environment = self.savepoints[index].1.clone();
            self.savepoints.truncate(index + 1);
        }
    }

    pub fn release(&mut self, name: &[u8]) {
        if let Some(index) = self.savepoints.iter().rposition(|(key, _)| key == name) {
            self.savepoints.truncate(index);
        }
    }

    pub fn finish(&mut self, commit: bool) {
        if let Some(before) = self.before.take() {
            if !commit {
                self.environment = before;
            }
        }
        self.environment.local_search_path = None;
        self.environment.local_application = None;
        self.savepoints.clear();
    }
}
