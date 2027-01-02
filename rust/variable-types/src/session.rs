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

use crate::{Snapshot, Isolation, Key, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock, Weak};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Source {
    Global,
    Database,
    Role,
    DatabaseRole,
    Client,
}

impl Source {
    fn name(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Database => "database",
            Self::Role => "user",
            Self::DatabaseRole => "database user",
            Self::Client => "client",
        }
    }
}

// The name and OID must move together. A local RESET masks a session
// assignment until transaction end, including after a savepoint rollback.
#[derive(Clone, Default, PartialEq)]
struct RoleSetting {
    session: Option<(u32, Value, bool)>,
    local: Option<Option<(u32, Value, bool)>>,
}

impl RoleSetting {
    #[inline]
    fn get(&self) -> Option<&(u32, Value, bool)> {
        self.local.as_ref().unwrap_or(&self.session).as_ref()
    }

    fn assign(&mut self, role: Option<(u32, String, bool)>, local: bool) {
        let value = role.map(|(oid, name, superuser)| (oid, Value::Text(name.into()), superuser));
        if local {
            self.local = Some(value);
        } else {
            self.local = None;
            self.session = value;
        }
    }
}

#[derive(Clone, PartialEq)]
struct FunctionScope {
    saved: BTreeMap<Key, Option<Value>>,
    role: RoleSetting,
}

#[derive(Clone, Default, PartialEq)]
struct Overrides {
    custom: BTreeMap<String, String>,
    custom_local: BTreeMap<String, String>,
    session: BTreeMap<Key, Value>,
    local: BTreeMap<Key, Value>,
    function_scopes: Vec<FunctionScope>,
    authorization: RoleSetting,
    role: RoleSetting,
}

/// Login identity and per-connection defaults outlive transaction overrides.
/// Keep them in one snapshot so a cached plan never needs to copy the map
/// or compare each key on every call.
#[derive(Clone, PartialEq)]
struct LoginSettings {
    identity: (u32, Value, bool),
    defaults: BTreeMap<Key, (Source, Value)>,
}

/// Only modified values are copied, on the first change after a savepoint.
/// RESET removes an override, so it restores the login value and its source.
#[derive(Clone)]
pub struct SessionSettings {
    // PostgreSQL retains the name of a placeholder after its first
    // assignment, even if a rollback removes its value.
    placeholders: Arc<BTreeMap<String, String>>,
    login: Arc<LoginSettings>,
    inherited: Arc<Snapshot>,
    values: Arc<Overrides>,
    before: Option<Arc<Overrides>>,
    savepoints: Vec<(Vec<u8>, Arc<Overrides>)>,
    path: OnceLock<Vec<String>>,
    report_pending: bool,
    reported: BTreeMap<Key, String>,
}

/// A prepared plan can depend on session-local parsing and name resolution.
/// Weak references observe copy-on-write changes without pinning savepoints,
/// temporary overrides, or the inherited snapshot in a plan cache.
pub struct PlanSettings {
    inherited: Weak<Snapshot>,
    overrides: Weak<Overrides>,
    login: Weak<LoginSettings>,
}

impl PlanSettings {
    /// Shared plans may come from another connection. Compare the full
    /// login and overrides only when the inherited configuration is the
    /// same snapshot. Expired weak references simply cause a miss.
    pub fn equivalent(&self, current: &SessionSettings) -> bool {
        self.matches(current)
            || (self.inherited.as_ptr() == Arc::as_ptr(&current.inherited)
                && self.login.upgrade().as_deref() == Some(current.login.as_ref())
                && self.overrides.upgrade().as_deref() == Some(current.values.as_ref()))
    }

    #[inline]
    pub fn matches(&self, current: &SessionSettings) -> bool {
        self.overrides.as_ptr() == Arc::as_ptr(&current.values)
            && self.inherited.as_ptr() == Arc::as_ptr(&current.inherited)
            && self.login.as_ptr() == Arc::as_ptr(&current.login)
    }
}

impl SessionSettings {
    pub fn plan_settings(&self) -> PlanSettings {
        PlanSettings {
            inherited: Arc::downgrade(&self.inherited),
            overrides: Arc::downgrade(&self.values),
            login: Arc::downgrade(&self.login),
        }
    }

    pub fn inherit(global: Arc<Snapshot>) -> Self {
        Self {
            placeholders: Arc::default(),
            login: Arc::new(LoginSettings {
                identity: (10, Value::Text("root".into()), true),
                defaults: BTreeMap::new(),
            }),
            inherited: global,
            values: Arc::default(),
            before: None,
            savepoints: Vec::new(),
            path: OnceLock::new(),
            report_pending: true,
            reported: BTreeMap::new(),
        }
    }

    /// Only reformat reportable settings after a change or scope exit.
    pub fn take_reports(&mut self) -> Vec<(&'static str, String)> {
        if !std::mem::take(&mut self.report_pending) {
            return Vec::new();
        }
        let mut changes = Vec::new();
        for key in Key::all().filter(|key| key.report()) {
            let value = self.get(key).unwrap_or_else(|| self.inherited.effective.get(key));
            let text = match value {
                Value::TimeZone(zone) => zone.parameter_status(),
                _ => key.show(value),
            };
            if self.reported.get(&key) != Some(&text) {
                self.reported.insert(key, text.clone());
                changes.push((key.name(), text));
            }
        }
        changes
    }

    /// A partial DateStyle assignment retains the other part of the current value.
    pub fn parse(&self, key: Key, text: &str) -> std::io::Result<Value> {
        key.parse_with(text, self.get(key).unwrap_or_else(|| key.default_value()))
    }

    pub fn apply_default(&mut self, source: Source, key: Key, value: Value) {
        assert!(key.session());
        self.report_pending |= key.report();
        if self
            .login
            .defaults
            .get(&key)
            .is_none_or(|(old, _)| source >= *old)
        {
            Arc::make_mut(&mut self.login)
                .defaults
                .insert(key, (source, value));
            if key == Key::SearchPath {
                self.path.take();
            }
        }
    }

    pub fn source(&self, key: Key, global: &Snapshot) -> &'static str {
        if !key.session() {
            global.source(key)
        } else if self.values.local.contains_key(&key) || self.values.session.contains_key(&key) {
            "session"
        } else if let Some((source, _)) = self.login.defaults.get(&key) {
            source.name()
        } else {
            self.inherited.source(key)
        }
    }

    pub fn reset_value(&self, key: Key) -> &Value {
        self.login.defaults
            .get(&key)
            .map(|(_, value)| value)
            .unwrap_or_else(|| self.inherited.effective.get(key))
    }

    fn configured(&self, key: Key) -> bool {
        self.values.local.contains_key(&key)
            || self.values.session.contains_key(&key)
            || self.login.defaults.contains_key(&key)
            || self.inherited.effective.find(key).is_some()
    }

    pub fn get(&self, key: Key) -> Option<&Value> {
        let key = match key {
            Key::TransactionIsolation if !self.configured(key) => Key::DefaultIsolation,
            Key::TransactionReadOnly if !self.configured(key) => Key::DefaultReadOnly,
            _ => key,
        };
        match key {
            Key::Role => return self.values.role.get().map(|(_, name, _)| name),
            Key::SessionAuthorization => {
                let identity = self.values.authorization.get().unwrap_or(&self.login.identity);
                return Some(&identity.1);
            }
            Key::IsSuperuser => return Some(if self.superuser() { &Value::Bool(true) } else { &Value::Bool(false) }),
            _ => {}
        }
        key.session().then(|| {
            self.values
                .local
                .get(&key)
                .or_else(|| self.values.session.get(&key))
                .unwrap_or_else(|| self.reset_value(key))
        })
    }

    /// No extension requests query identifiers in auto mode.
    pub fn compute_query_id(&self) -> bool {
        matches!(self.get(Key::ComputeQueryId), Some(Value::Text(mode)) if mode == "on")
    }

    pub fn max_parallel_workers(&self) -> usize {
        let Some(Value::Integer(workers)) = self.get(Key::MaxParallelWorkers) else {
            unreachable!()
        };
        usize::try_from(*workers).expect("validated max_parallel_workers")
    }

    pub fn work_mem_bytes(&self) -> usize {
        let Some(Value::Integer(kb)) = self.get(Key::WorkMem) else { unreachable!() };
        usize::try_from(*kb * 1024).unwrap_or(usize::MAX)
    }

    pub fn hash_mem_bytes(&self) -> usize {
        let multiplier = self.get(Key::HashMemMultiplier).unwrap().real();
        (self.work_mem_bytes() as f64 * multiplier) as usize
    }

    pub fn default_random_page_cost() -> f64 {
        Key::RandomPageCost.default_value().real()
    }

    pub fn random_page_cost(&self) -> f64 {
        self.get(Key::RandomPageCost).unwrap().real()
    }

    pub fn boolean(&self, key: Key) -> bool {
        let Some(Value::Bool(value)) = self.get(key) else {
            unreachable!()
        };
        *value
    }

    pub fn isolation(&self) -> Isolation {
        let Some(Value::Isolation(value)) = self.get(Key::TransactionIsolation) else {
            unreachable!()
        };
        *value
    }

    pub fn search_path(&self) -> &[String] {
        self.path.get_or_init(|| {
            let Some(Value::Text(path)) = self.get(Key::SearchPath) else {
                unreachable!()
            };
            parse_path(path).expect("validated search_path")
        })
    }

    fn edit(&mut self, transaction: bool) -> &mut Overrides {
        if transaction && self.before.is_none() {
            self.before = Some(self.values.clone());
        }
        Arc::make_mut(&mut self.values)
    }

    pub fn assign(&mut self, key: Key, value: Option<Value>, local: bool, transaction: bool) {
        assert!(key.session());
        self.report_pending |= key.report();
        if local && !transaction {
            return;
        }
        if key == Key::SearchPath {
            self.path.take();
        }
        let value = if local {
            Some(value.unwrap_or_else(|| self.reset_value(key).clone()))
        } else {
            value
        };
        let changes = self.edit(transaction);
        let target = if local {
            &mut changes.local
        } else {
            // A plain SET supersedes every enclosing function's SET option.
            for scope in &mut changes.function_scopes {
                scope.saved.remove(&key);
            }
            changes.local.remove(&key);
            &mut changes.session
        };
        if let Some(value) = value {
            target.insert(key, value);
        } else {
            target.remove(&key);
        }
    }

    pub fn enter_function(&mut self, options: Vec<(Key, Value)>) {
        let mut saved = BTreeMap::new();
        for (key, value) in options {
            saved.entry(key).or_insert_with(|| self.values.local.get(&key).cloned());
            self.assign(key, Some(value), true, true);
        }
        let changes = self.edit(true);
        changes.function_scopes.push(FunctionScope { saved, role: changes.role.clone() });
    }

    pub fn exit_function(&mut self) {
        // SET may persist, but a SECURITY DEFINER identity never escapes the call.
        let changes = self.edit(true);
        let FunctionScope { saved, role } = changes.function_scopes.pop().expect("function settings scope");
        changes.role = role;
        for (key, value) in saved {
            self.report_pending |= key.report();
            if key == Key::SearchPath {
                self.path.take();
            }
            if let Some(value) = value {
                self.edit(true).local.insert(key, value);
            } else {
                self.edit(true).local.remove(&key);
            }
        }
    }

    pub fn set_login(&mut self, oid: u32, name: String, superuser: bool) {
        Arc::make_mut(&mut self.login).identity = (oid, Value::Text(name.into()), superuser);
        self.report_pending = true;
    }

    pub fn can_authorize(&self, oid: u32) -> bool {
        self.login.identity.2 || self.login.identity.0 == oid
    }

    #[inline]
    pub fn current_role(&self) -> u32 {
        self.values.role.get().map_or_else(|| self.session_role(), |(oid, _, _)| *oid)
    }

    #[inline]
    pub fn session_role(&self) -> u32 {
        self.values.authorization.get()
            .map_or(self.login.identity.0, |(oid, _, _)| *oid)
    }

    pub fn superuser(&self) -> bool {
        self.values.role.get()
            .or(self.values.authorization.get())
            .map_or(self.login.identity.2, |(_, _, flag)| *flag)
    }

    pub fn session_superuser(&self) -> bool {
        self.values.authorization.get()
            .map_or(self.login.identity.2, |(_, _, flag)| *flag)
    }

    pub fn session_user(&self) -> &str {
        match self.get(Key::SessionAuthorization) {
            Some(Value::Text(name)) => name,
            _ => "root",
        }
    }

    pub fn current_user(&self) -> &str {
        match self.get(Key::Role) {
            Some(Value::Text(name)) => name,
            _ => self.session_user(),
        }
    }

    /// A nested statement inherits the caller's effective settings. Its
    /// identity was resolved separately and must stay local to the call.
    pub fn with_execution_identity(&self, active: &Self) -> Self {
        let mut frame = self.clone();
        frame.login.clone_from(&active.login);
        let values = Arc::make_mut(&mut frame.values);
        values.authorization.clone_from(&active.values.authorization);
        values.role.clone_from(&active.values.role);
        frame
    }

    /// Identity changes follow the GUC transaction and savepoint stack,
    /// but only the SQL role resolver can set them.
    pub fn set_identity(&mut self, authorization: bool, role: Option<(u32, String, bool)>, local: bool, transaction: bool) {
        if local && !transaction {
            return;
        }
        self.report_pending = true;
        let values = self.edit(transaction);
        if authorization {
            values.role.assign(None, local);
            values.authorization.assign(role, local);
        } else {
            values.role.assign(role, local);
        }
    }

    pub fn custom_label(&self, name: &str) -> Option<&str> {
        self.placeholders.get(&name.to_ascii_lowercase()).map(String::as_str)
    }

    pub fn custom(&self, name: &str) -> Option<&str> {
        let name = name.to_ascii_lowercase();
        self.placeholders.contains_key(&name).then(|| {
            self.values.custom_local.get(&name).or_else(|| self.values.custom.get(&name))
                .map_or("", String::as_str)
        })
    }

    pub fn assign_custom(&mut self, name: &str, value: &str, local: bool, transaction: bool) {
        let original = name;
        let name = original.to_ascii_lowercase();
        if !self.placeholders.contains_key(&name) {
            Arc::make_mut(&mut self.placeholders).insert(name.clone(), original.to_owned());
        }
        if local && !transaction { return; }
        let values = self.edit(transaction);
        if local {
            values.custom_local.insert(name, value.to_owned());
        } else {
            values.custom_local.remove(&name);
            values.custom.insert(name, value.to_owned());
        }
    }

    pub fn reset_all(&mut self, transaction: bool) {
        self.report_pending = true;
        self.path.take();
        let values = self.edit(transaction);
        values.local.clear();
        values.custom.clear();
        values.custom_local.clear();
        values.session.retain(|key, _| !key.session());
    }

    pub fn savepoint(&mut self, name: &[u8]) {
        self.savepoints.push((name.to_vec(), self.values.clone()));
    }

    /// Number of live named scopes, including shadowed names. Session resources
    /// follow this depth after rollback (target retained) and release (removed).
    pub fn savepoint_depth(&self) -> usize {
        self.savepoints.len()
    }

    pub fn last_savepoint(&self) -> Option<&[u8]> {
        self.savepoints.last().map(|(name, _)| name.as_slice())
    }

    pub fn rollback_to(&mut self, name: &[u8]) {
        if let Some(i) = self.savepoints.iter().rposition(|(key, _)| key == name) {
            self.savepoints.truncate(i + 1);
            self.restore_savepoint();
        }
    }

    pub fn restore_savepoint(&mut self) {
        if let Some((_, values)) = self.savepoints.last() {
            self.values = values.clone();
            self.report_pending = true;
            self.path.take();
        }
    }

    pub fn release(&mut self, name: &[u8]) {
        if let Some(i) = self.savepoints.iter().rposition(|(key, _)| key == name) {
            self.savepoints.truncate(i);
        }
    }


    pub fn finish(&mut self, commit: bool) {
        self.savepoints.clear();
        if let Some(old) = self.before.take() {
            self.report_pending = true;
            if !commit {
                self.values = old;
            } else if !self.values.local.is_empty() || !self.values.custom_local.is_empty()
                || self.values.role.local.is_some() || self.values.authorization.local.is_some()
            {
                let values = Arc::make_mut(&mut self.values);
                values.local.clear();
                values.custom_local.clear();
                values.role.local = None;
                values.authorization.local = None;
            }
            self.path.take();
        }
    }
}

pub(crate) fn parse_path(mut input: &str) -> Option<Vec<String>> {
    let mut names = Vec::new();
    input = input.trim();
    while !input.is_empty() {
        let name = if let Some(rest) = input.strip_prefix('"') {
            input = rest;
            let mut name = String::new();
            loop {
                let (part, rest) = input.split_once('"')?;
                name.push_str(part);
                input = rest;
                if let Some(rest) = input.strip_prefix('"') {
                    name.push('"');
                    input = rest;
                } else {
                    break;
                }
            }
            name
        } else {
            let end = input
                .find(|c: char| c == ',' || c.is_whitespace())
                .unwrap_or(input.len());
            let (name, rest) = input.split_at(end);
            if name.is_empty() {
                return None;
            }
            input = rest;
            name.to_ascii_lowercase()
        };
        names.push(name);
        input = input.trim_start();
        if input.is_empty() {
            break;
        }
        input = input.strip_prefix(',')?.trim_start();
        if input.is_empty() {
            return None;
        }
    }
    Some(names)
}
