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
use std::sync::{Arc, OnceLock};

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
#[derive(Clone, Default)]
struct RoleSetting {
    session: Option<(u32, Value, bool)>,
    local: Option<Option<(u32, Value, bool)>>,
}

impl RoleSetting {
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

#[derive(Clone)]
struct FunctionScope {
    saved: BTreeMap<Key, Option<Value>>,
    role: RoleSetting,
}

#[derive(Clone, Default)]
struct Overrides {
    custom: BTreeMap<String, String>,
    custom_local: BTreeMap<String, String>,
    session: BTreeMap<Key, Value>,
    local: BTreeMap<Key, Value>,
    function_scopes: Vec<FunctionScope>,
    authorization: RoleSetting,
    role: RoleSetting,
}

/// Only modified values are copied, on the first change after a savepoint.
/// RESET removes an override, so it restores the login value and its source.
#[derive(Clone)]
pub struct SessionSettings {
    // PostgreSQL retains the name of a placeholder after its first
    // assignment, even if a rollback removes its value.
    placeholders: Arc<BTreeMap<String, String>>,
    login: (u32, Value, bool),
    inherited: Arc<Snapshot>,
    defaults: BTreeMap<Key, (Source, Value)>,
    values: Arc<Overrides>,
    before: Option<Arc<Overrides>>,
    savepoints: Vec<(Vec<u8>, Arc<Overrides>)>,
    path: OnceLock<Vec<String>>,
    report_pending: bool,
    reported: BTreeMap<Key, String>,
}

impl SessionSettings {
    pub fn inherit(global: Arc<Snapshot>) -> Self {
        Self {
            placeholders: Arc::default(),
            login: (10, Value::Text("root".into()), true),
            inherited: global,
            defaults: BTreeMap::new(),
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
            .defaults
            .get(&key)
            .is_none_or(|(old, _)| source >= *old)
        {
            self.defaults.insert(key, (source, value));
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
        } else if let Some((source, _)) = self.defaults.get(&key) {
            source.name()
        } else {
            self.inherited.source(key)
        }
    }

    pub fn reset_value(&self, key: Key) -> &Value {
        self.defaults
            .get(&key)
            .map(|(_, value)| value)
            .unwrap_or_else(|| self.inherited.effective.get(key))
    }

    fn configured(&self, key: Key) -> bool {
        self.values.local.contains_key(&key)
            || self.values.session.contains_key(&key)
            || self.defaults.contains_key(&key)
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
            Key::SessionAuthorization => return Some(&self.values.authorization.get().unwrap_or(&self.login).1),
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

    pub fn effective_io_concurrency(&self) -> usize {
        let Some(Value::Integer(concurrency)) = self.get(Key::EffectiveIoConcurrency) else {
            unreachable!()
        };
        usize::try_from(*concurrency).expect("validated effective_io_concurrency")
    }

    pub fn track_io_timing(&self) -> bool {
        self.boolean(Key::TrackIoTiming)
    }

    pub fn max_parallel_maintenance_workers(&self) -> usize {
        let Some(Value::Integer(workers)) = self.get(Key::MaxParallelMaintenanceWorkers) else {
            unreachable!()
        };
        usize::try_from(*workers).expect("validated max_parallel_maintenance_workers")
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
        self.login = (oid, Value::Text(name.into()), superuser);
        self.report_pending = true;
    }

    pub fn can_authorize(&self, oid: u32) -> bool {
        self.login.2 || self.login.0 == oid
    }

    pub fn current_role(&self) -> u32 {
        self.values.role.get().map_or_else(|| self.session_role(), |(oid, _, _)| *oid)
    }

    pub fn session_role(&self) -> u32 {
        self.values.authorization.get().map_or(self.login.0, |(oid, _, _)| *oid)
    }

    pub fn superuser(&self) -> bool {
        self.values.role.get().or(self.values.authorization.get()).map_or(self.login.2, |(_, _, flag)| *flag)
    }

    pub fn session_superuser(&self) -> bool {
        self.values.authorization.get().map_or(self.login.2, |(_, _, flag)| *flag)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_definer_roles_do_not_escape_with_session_assignments() {
        let mut settings = SessionSettings::inherit(Arc::new(Snapshot::default()));
        settings.set_identity(false, Some((10, "caller".into(), false)), false, false);
        settings.enter_function(vec![]);
        settings.set_identity(false, Some((20, "owner".into(), true)), false, true);
        settings.enter_function(vec![]);
        settings.set_identity(false, Some((30, "inner".into(), false)), false, true);
        settings.assign(Key::WorkMem, Some(Value::Integer(8000)), false, true);
        settings.exit_function();
        assert_eq!(settings.current_role(), 20);
        assert!(settings.superuser());
        settings.exit_function();
        assert_eq!(settings.current_role(), 10);
        assert!(!settings.superuser());
        assert_eq!(settings.get(Key::WorkMem), Some(&Value::Integer(8000)));
        settings.finish(false);
        assert_eq!(settings.current_role(), 10);
        assert_eq!(settings.get(Key::WorkMem), Some(Key::WorkMem.default_value()));
    }

    #[test]
    fn nested_function_options_restore_local_overrides_unless_set_for_the_session() {
        let mut settings = SessionSettings::inherit(Arc::new(Snapshot::default()));
        let key = Key::WorkMem;
        settings.assign(key, Some(Value::Integer(500)), true, true);
        settings.enter_function(vec![(key, Value::Integer(400))]);
        settings.enter_function(vec![(key, Value::Integer(300))]);
        settings.assign(key, Some(Value::Integer(200)), true, true);
        assert_eq!(settings.get(key), Some(&Value::Integer(200)));
        settings.exit_function();
        assert_eq!(settings.get(key), Some(&Value::Integer(400)));
        settings.exit_function();
        assert_eq!(settings.get(key), Some(&Value::Integer(500)));

        settings.enter_function(vec![(key, Value::Integer(400))]);
        settings.enter_function(vec![(key, Value::Integer(300))]);
        settings.assign(key, Some(Value::Integer(100)), false, true);
        settings.exit_function();
        settings.exit_function();
        assert_eq!(settings.get(key), Some(&Value::Integer(100)));
        settings.finish(false);
        assert_eq!(settings.get(key), Some(key.default_value()));
    }

    #[test]
    fn compute_query_id_accepts_only_complete_enum_names_and_boolean_aliases() {
        let mut session = SessionSettings::inherit(Arc::default());
        let key = Key::named(b"compute_query_id").unwrap();
        assert_eq!(key.context(), "superuser");
        assert_eq!(key.vartype(), "enum");
        assert_eq!(key.choices().unwrap(), &["auto", "on", "off"]);
        assert_eq!(key.show(session.get(key).unwrap()), "auto");
        assert!(!session.compute_query_id());
        for (input, expected) in [
            ("AUTO", "auto"),
            ("ON", "on"),
            ("true", "on"),
            ("YES", "on"),
            ("1", "on"),
            ("off", "off"),
            ("FALSE", "off"),
            ("no", "off"),
            ("0", "off"),
        ] {
            let value = session.parse(key, input).unwrap();
            session.assign(key, Some(value), false, false);
            assert_eq!(key.show(session.get(key).unwrap()), expected);
            assert_eq!(session.compute_query_id(), expected == "on");
        }
        for invalid in ["aut", "reg", "ReGrEsS", "o", "of", "t", "f", "y", "n", "2", " on "] {
            assert!(session.parse(key, invalid).is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn compute_query_id_tracks_local_overrides_and_reset() {
        let mut session = SessionSettings::inherit(Arc::default());
        let key = Key::ComputeQueryId;
        session.assign(key, Some(session.parse(key, "on").unwrap()), false, false);
        session.assign(key, Some(session.parse(key, "off").unwrap()), true, true);
        assert!(!session.compute_query_id());
        session.finish(true);
        assert!(session.compute_query_id());
        session.assign(key, None, false, false);
        assert!(!session.compute_query_id());
    }

    #[test]
    fn effective_io_concurrency_accepts_zero_and_respects_local_overrides() {
        let mut session = SessionSettings::inherit(Arc::default());
        let key = Key::EffectiveIoConcurrency;
        assert_eq!(key.display_bounds(), Some(("0".into(), "1000".into())));
        assert_eq!(session.effective_io_concurrency(), 16);
        for invalid in ["-1", "1001", "1kB"] {
            assert!(session.parse(key, invalid).is_err(), "accepted {invalid}");
        }
        session.assign(key, Some(session.parse(key, "0").unwrap()), false, false);
        assert_eq!(session.effective_io_concurrency(), 0);
        session.assign(key, Some(session.parse(key, "1000").unwrap()), true, true);
        assert_eq!(session.effective_io_concurrency(), 1000);
        session.finish(true);
        assert_eq!(session.effective_io_concurrency(), 0);
        session.assign(key, None, false, false);
        assert_eq!(session.effective_io_concurrency(), 16);
    }

    #[test]
    fn maintenance_worker_limit_respects_local_overrides_independently_of_parallel_workers() {
        let mut session = SessionSettings::inherit(Arc::default());
        let key = Key::MaxParallelMaintenanceWorkers;
        assert_eq!(session.max_parallel_maintenance_workers(), 2);
        session.assign(key, Some(Value::Integer(0)), false, false);
        session.assign(key, Some(Value::Integer(16)), true, true);
        assert_eq!(session.max_parallel_maintenance_workers(), 16);
        assert_eq!(session.max_parallel_workers(), 8);
        session.finish(true);
        assert_eq!(session.max_parallel_maintenance_workers(), 0);
    }

    #[test]
    fn random_page_cost_uses_full_precision_but_displays_six_digits() {
        let mut session = SessionSettings::inherit(Arc::default());
        let key = Key::RandomPageCost;
        assert_eq!(SessionSettings::default_random_page_cost(), 4.0);
        assert_eq!(session.random_page_cost(), 4.0);
        assert_eq!(key.display_bounds(), Some(("0".into(), "1.79769e+308".into())));
        for (input, display) in [
            ("1.23456789", "1.23457"),
            ("999999.9", "1e+06"),
            ("100000", "100000"),
            ("9.999999e-5", "0.0001"),
            ("1e-50", "1e-50"),
            ("1.7976931348623157e308", "1.79769e+308"),
            ("-0.0", "-0"),
            ("0e-9999", "0"),
        ] {
            let value = session.parse(key, input).unwrap();
            assert_eq!(key.show(&value), display);
            session.assign(key, Some(value), false, false);
            assert_eq!(session.random_page_cost().to_bits(), input.parse::<f64>().unwrap().to_bits());
        }
        for invalid in ["-1", "NaN", "Infinity", "1e309", "1e-9999", "1e-320"] {
            assert!(session.parse(key, invalid).is_err(), "accepted {invalid}");
        }
    }

    #[test]
    fn a_registered_variable_inherits_and_is_owned_by_each_session() {
        let key = Key::TransactionReadOnly;
        let mut global = Arc::new(Snapshot::default());
        let mut first = SessionSettings::inherit(Arc::clone(&global));
        Arc::make_mut(&mut global)
            .effective
            .set(key, key.parse("on").unwrap());
        let second = SessionSettings::inherit(global);

        assert!(!first.boolean(key));
        assert!(second.boolean(key));
        first.assign(Key::StandardStrings, Some(Value::Bool(false)), false, false);
        assert!(!first.boolean(Key::StandardStrings));
        assert!(second.boolean(Key::StandardStrings));
        assert!(first.get(Key::Port).is_none());
    }
}
