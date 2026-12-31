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

use super::{system_view, Key, QueryRows, Session};

use super::{Access, AttemptSettings};

pub(super) struct Environment<'a> {
    pub(super) session: &'a Session,
    tx: &'a engine::Transaction,
    pub(super) restarted: Option<std::sync::Arc<engine::Transaction>>,
    pub(super) transitions: &'a [crate::rows::CommonRows],
    current: Option<Box<variables::SessionSettings>>,
    pub(super) attempt: &'a AttemptSettings,
}

impl<'a> Environment<'a> {
    pub(super) fn transaction(&self) -> &engine::Transaction {
        self.restarted.as_deref().unwrap_or(self.tx)
    }

    pub(super) fn settings(&self) -> &variables::SessionSettings {
        self.current.as_deref().unwrap_or_else(|| self.session.execution_settings())
    }

    pub(super) fn access(&self) -> error::Result<Access<'_>> {
        let snapshot = match &self.session.worker {
            Some(worker) => worker.snapshot.clone(),
            None => self
                .session
                .instance
                .engine()
                .catalog_snapshot(self.transaction())?,
        };
        Ok(self.access_at(snapshot))
    }

    pub(super) fn access_at(&self, snapshot: engine::Snapshot) -> Access<'_> {
        self.access_with(snapshot, self.settings(), self.transaction())
    }

    // Only the session's own settings can outlive this environment. A staged
    // settings image belongs to the current operation.
    pub(super) fn session_access(&self, snapshot: engine::Snapshot) -> Option<Access<'a>> {
        // A replacement transaction belongs to this environment, not the session.
        (self.current.is_none() && self.restarted.is_none()).then(|| {
            self.access_with(snapshot, self.session.execution_settings(), self.tx)
        })
    }

    fn access_with<'s>(
        &self,
        snapshot: engine::Snapshot,
        settings: &'s variables::SessionSettings,
        owner: &'s engine::Transaction,
    ) -> Access<'s>
    where
        'a: 's,
    {
        Access {
            memory: &self.session.memory,
            statement: None, prepared: Some(&self.session.statements),
            cursors: Some(crate::session::cursor::View { sql: &self.session.activity.cursors, procedural: &self.session.portals }),
            common: &[], transition_tables: self.transitions,
            transaction_micros: Some(self.session.transaction_timestamp),
            statement_settings: Some(self.attempt),
            path: self.session.path_for(settings),
            settings: Some((self.session.config.as_ref(), settings)),
            bindings: Default::default(),
            owner: Some(owner),
            reads: None,
            instance: &self.session.instance,
            snapshot,
        }
    }
}

impl Session {
    #[inline]
    pub(super) fn path_for_user<'a>(
        &'a self, schemas: &'a [String], user: &'a str,
    ) -> catalog::SearchPath<'a> {
        let temporary = self.worker.as_ref().and_then(|w| w.temporary.as_ref()).or(self.temporary.get());
        catalog::SearchPath::new(schemas, user).with_temporary(temporary)
    }

    #[inline]
    pub(super) fn path_for<'a>(&'a self, settings: &'a variables::SessionSettings) -> catalog::SearchPath<'a> {
        self.path_for_user(settings.search_path(), settings.current_user())
    }

    pub(super) fn environment<'a>(
        &'a self,
        tx: &'a engine::Transaction,
        attempt: &'a AttemptSettings,
    ) -> Environment<'a> {
        Environment {
            session: self,
            tx,
            restarted: None,
            transitions: &[],
            current: attempt.borrow().clone(),
            attempt,
        }
    }

    #[inline]
    pub(super) fn search_path(&self) -> catalog::SearchPath<'_> {
        self.path_for(self.execution_settings())
    }

    pub(super) fn custom_name(name: &[u8]) -> error::Result<Option<&str>> {
        if !name.contains(&b'.') || Key::named(name).is_some() { return Ok(None); }
        let name = std::str::from_utf8(name).map_err(|_| sql_error::syntax())?;
        if !name.split('.').all(|part| !part.is_empty() && part.bytes().enumerate().all(|(i, c)|
            c.is_ascii_alphabetic() || c >= 128 || c == b'_' || (i > 0 && (c.is_ascii_digit() || c == b'$'))
        )) {
            let mut error = sql_error::Diagnostic::error(sql_error::SqlState::INVALID_NAME,
                format!(r#"invalid configuration parameter name "{name}""#));
            error.detail = Some("Custom parameter names must be two or more simple identifiers separated by dots.".into());
            return Err(error.into());
        }
        if name.split('.').next().is_some_and(|n| n.eq_ignore_ascii_case("plpgsql")) {
            let mut error = sql_error::Diagnostic::error(sql_error::SqlState::INVALID_NAME,
                format!(r#"invalid configuration parameter name "{name}""#));
            error.detail = Some(r#""plpgsql" is a reserved prefix."#.into());
            return Err(error.into());
        }
        Ok(Some(name))
    }

    pub(super) fn parameter_key(name: &[u8]) -> Option<Key> {
        Key::named(name)
    }

    fn listed_parameters() -> impl Iterator<Item = Key> {
        // Identity parameters can be queried individually and reported on login.
        Key::all().filter(|key| {
            !matches!(key, Key::Role | Key::SessionAuthorization | Key::IsSuperuser)
        })
    }

    pub(super) fn session_key(name: &[u8]) -> error::Result<Key> {
        let key = Self::parameter_key(name).ok_or_else(|| crate::diagnostic::unknown_variable(name))?;
        Self::require_session_key(key)
    }

    pub(super) fn require_session_key(key: Key) -> error::Result<Key> {
        if !key.session() {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::CANT_CHANGE_RUNTIME_PARAM,
                format!(
                    "parameter \"{}\" cannot be changed in a session",
                    key.name()
                ),
            )
            .into());
        }
        Ok(key)
    }

    // A running transaction keeps its mode even if its defaults are changed.
    pub(super) fn parameter<'a>(
        &'a self,
        key: Key,
        global: &'a variables::Settings,
    ) -> std::borrow::Cow<'a, variables::Value> {
        Self::effective_parameter(key, global, &self.settings, self.active.as_ref())
    }

    pub(super) fn effective_parameter<'a>(
        key: Key,
        global: &'a variables::Settings,
        settings: &'a super::SessionSettings,
        transaction: Option<&engine::Transaction>,
    ) -> std::borrow::Cow<'a, variables::Value> {
        use std::borrow::Cow;
        use variables::Value;
        match (key, transaction) {
            (Key::TransactionIsolation, Some(tx)) => {
                Cow::Owned(Value::Isolation(super::config_isolation(tx.isolation())))
            }
            (Key::TransactionReadOnly, Some(tx)) => Cow::Owned(Value::Bool(tx.is_read_only())),
            _ => Cow::Borrowed(settings.get(key).unwrap_or_else(|| global.get(key))),
        }
    }

    pub(crate) fn settings_rows(
        config: &dyn variables::instance::Configuration,
        settings: &variables::SessionSettings,
        owner: Option<&engine::Transaction>,
        project: impl Fn(Key, [values::ScalarValue; 13]) -> Vec<values::ScalarValue>,
    ) -> Vec<Vec<values::ScalarValue>> {
        use system_view::text;
        use values::ScalarValue;
        let snapshot = config.snapshot();
        Self::listed_parameters()
            .map(|key| {
                let value = Self::effective_parameter(key, &snapshot.effective, settings, owner);
                let reset = if key.session() {
                    settings.reset_value(key)
                } else {
                    &value
                };
                let (min, max) = key.display_bounds().unzip();
                project(key, [
                    text(key.name()),
                    text(key.raw(&value)),
                    text(key.context()),
                    text(key.vartype()),
                    text(settings.source(key, &snapshot)),
                    ScalarValue::bigint(i64::from(snapshot.pending_restart(key))),
                    key.unit().map_or(ScalarValue::NULL, text),
                    text(key.description()),
                    text(key.raw(key.default_value())),
                    text(key.raw(reset)),
                    min.map_or(ScalarValue::NULL, text),
                    max.map_or(ScalarValue::NULL, text),
                    key.choices().map_or(ScalarValue::NULL, |choices| {
                        text(sql_types::postgres::encode_text_array(
                            choices.iter().map(|s| s.to_string()),
                        ))
                    }),
                ])
            })
            .collect()
    }

    pub(super) fn show_parameter(&self, name: &[u8]) -> error::Result<QueryRows> {
        use sql_types::postgres::Oid;
        use system_view::{column, text};
        let global = self.config.snapshot();
        let show = |key: Key| key.show(&self.parameter(key, &global.effective));
        if name.eq_ignore_ascii_case(b"all") {
            return Ok((
                [b"name".as_slice(), b"setting", b"description"]
                    .map(|n| column(n, Oid::TEXT))
                    .into(),
                Self::listed_parameters()
                    .map(|key| vec![text(key.name()), text(show(key)), text(key.description())])
                    .collect(),
            ));
        }
        if let Some(label) = std::str::from_utf8(name).ok().and_then(|n| self.settings.custom_label(n)) {
            let value = self.settings.custom(label).ok_or_else(|| crate::diagnostic::unknown_variable(name))?;
            return Ok((vec![column(label.as_bytes(), Oid::TEXT)], vec![vec![text(value)]]));
        }
        let key = Self::parameter_key(name).ok_or_else(|| crate::diagnostic::unknown_variable(name))?;
        Ok((
            vec![column(key.name().as_bytes(), Oid::TEXT)],
            vec![vec![text(show(key))]],
        ))
    }

    pub(super) fn function_settings(&self, settings: &[parser::Node]) -> error::Result<Vec<(Key, String)>> {
        use sql_error::{Diagnostic, SqlState};
        let mut options = Vec::new();
        for action in settings {
            // Role has a dedicated identity stack. Parse its value here, but
            // leave authorization to the routine's catalog snapshot.
            if action.as_text().eq_ignore_ascii_case(b"role") {
                options.retain(|(existing, _)| *existing != Key::Role);
                if let Some(value) = self.parameter_input(Key::Role, action)? {
                    options.push((Key::Role, value.to_string()));
                }
                continue;
            }
            let name = if action.as_text().eq_ignore_ascii_case(b"seed") {
                "seed"
            } else {
                let key = Self::session_key(action.as_text())?;
                options.retain(|(existing, _)| *existing != key);
                let Some(value) = self.parameter_input(key, action)? else { continue };
                // Function definition runs with a statement snapshot. Check
                // transaction mode changes before testing function-local scope.
                match key {
                    Key::TransactionIsolation if value != *self.parameter(key, &self.config.snapshot().effective) =>
                        return Err(Diagnostic::error(SqlState::ACTIVE_SQL_TRANSACTION,
                            "SET TRANSACTION ISOLATION LEVEL must be called before any query").into()),
                    Key::TransactionIsolation | Key::TransactionReadOnly => key.name(),
                    _ => {
                        options.push((key, key.show(&value)));
                        continue;
                    }
                }
            };
            return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                format!(r#"parameter "{name}" cannot be set locally in functions"#)).into());
        }
        Ok(options)
    }

    pub(super) fn invalid_null_parameter(name: &str) -> error::Error {
        sql_error::Diagnostic::error(sql_error::SqlState::INVALID_PARAMETER_VALUE,
            format!("NULL is an invalid value for {name}")).into()
    }

    pub(super) fn parameter_input(
        &self,
        key: Key,
        action: &parser::Node,
    ) -> error::Result<Option<variables::Value>> {
        self.parameter_input_for(&self.settings, key, action)
    }

    pub(super) fn parameter_input_for(
        &self,
        settings: &variables::SessionSettings,
        key: Key,
        action: &parser::Node,
    ) -> error::Result<Option<variables::Value>> {
        self.check_parameter_access(key)?;
        let nodes = parser::setting_assignments(action);
        if nodes
            .first()
            .is_some_and(|n| n.kind() == parser::NodeKind::ParameterFromCurrent)
        {
            return Ok(Some(
                Self::effective_parameter(key, &self.config.snapshot().effective, settings, self.active.as_ref())
                    .into_owned(),
            ));
        }
        if nodes.len() > 1 && !matches!(key, Key::SearchPath | Key::DateStyle) {
            return Err(sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_PARAMETER_VALUE,
                format!("SET {} takes only one argument", key.name()),
            )
            .into());
        }
        if nodes.is_empty() {
            return Ok(None);
        }
        if nodes[0].kind() == parser::NodeKind::Null {
            return match key {
                Key::SearchPath => Self::parse_parameter(&self.settings, key, "").map(Some),
                // An empty list specifies neither format nor field order.
                Key::DateStyle => Ok(self.settings.get(key).cloned()),
                _ => Err(Self::invalid_null_parameter(std::str::from_utf8(action.as_text())?)),
            };
        }
        let mut parts = Vec::new();
        for node in nodes {
            let name = std::str::from_utf8(node.as_text()).map_err(|_| sql_error::syntax())?;
            if key == Key::SearchPath {
                parts.push(sql_types::postgres::identifier::quote(name.to_owned()));
            } else {
                parts.push(name.to_owned());
            }
        }
        Self::parse_parameter(settings, key, &parts.join(", ")).map(Some)
    }

    pub(super) fn parse_parameter(
        settings: &variables::SessionSettings, key: Key, text: &str,
    ) -> error::Result<variables::Value> {
        // PostgreSQL accepts unambiguous Boolean prefixes such as "t" and
        // "of". Keep configuration-file parsing separate from SQL input.
        let text = if matches!(key.default_value(), variables::Value::Bool(_)) {
            match sql_types::postgres::parse_boolean(text) {
                Some(true) => "on",
                Some(false) => "off",
                None => text,
            }
        } else { text };
        settings.parse(key, text).map_err(|e| {
            if matches!(key.default_value(), variables::Value::Bool(_)) && e.kind() == std::io::ErrorKind::InvalidInput {
                return sql_error::Diagnostic::error(sql_error::SqlState::INVALID_PARAMETER_VALUE,
                    format!(r#"parameter "{}" requires a Boolean value"#, key.name())).into();
            }
            let Some(choices) = key.choices() else {
                return crate::diagnostic::configuration(e);
            };
            let mut report = sql_error::Diagnostic::error(
                sql_error::SqlState::INVALID_PARAMETER_VALUE,
                format!(r#"invalid value for parameter "{}": "{text}""#, key.name()),
            );
            report.hint = Some(format!("Available values: {}.", choices.join(", ")));
            report.into()
        })
    }

    pub(super) fn alter_defaults(&mut self, node: &parser::Node) -> error::Result<&'static str> {
        let command = ::ddl::command::SessionDefaults::prepare(node, |action| {
            let key = Self::session_key(action.as_text())?;
            let value = self.parameter_input(key, action)?.map(|value| {
                // pg_db_role_setting preserves the spelling of validated
                // boolean inputs. FROM CURRENT has no input token.
                if let variables::Value::Bool(_) = value {
                    if let [input] = parser::setting_assignments(action) {
                        if input.kind() != parser::NodeKind::ParameterFromCurrent {
                            return String::from_utf8_lossy(input.as_text()).into_owned();
                        }
                    }
                    key.show(&value)
                } else {
                    value.to_string()
                }
            });
            Ok((key.name(), value))
        })?;
        self.with_session_transaction(|session, tx| {
            if tx.is_read_only() {
                return Err(error::transaction::Failure::ReadOnly.into());
            }
            command.execute(&session.ddl_context(tx)?, |name| {
                session.execution_settings().superuser()
                    || Key::named(name.as_bytes()).is_some_and(|key| !key.superuser_only())
            })
        })
    }
}
