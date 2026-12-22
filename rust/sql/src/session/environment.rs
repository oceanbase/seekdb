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

use super::{functions::AttemptSettings, system_view, Access, Key, QueryRows, Session};
use crate::{rows::table_name, TableReference};

// A bind sees one search path even if execution calls set_config recursively.
pub(super) struct Environment<'a> {
    session: &'a Session,
    tx: &'a engine::Transaction,
    pub(super) transitions: Option<std::sync::Arc<crate::rows::TransitionTables>>,
    current: Option<std::sync::Arc<variables::SessionSettings>>,
}

impl Environment<'_> {
    pub(super) fn settings(&self) -> &variables::SessionSettings {
        self.current.as_deref().unwrap_or(&self.session.settings)
    }

    pub(super) fn access(&self) -> error::Result<Access<'_>> {
        let snapshot=match &self.session.worker {
            Some(worker)=>worker.snapshot.clone(),
            None=>self.session.instance.engine().catalog_snapshot(self.tx)?,
        };
        Ok(self.access_at(snapshot))
    }

    pub(super) fn access_at(&self,snapshot:engine::Snapshot)->Access<'_> {
        let settings = self.settings();
        Access {
            memory: &self.session.memory,
            parallel_worker: self.session.worker.is_some(),
            transitions: self.transitions.clone(),
            path: self.session.path_for(settings),
            settings: Some((self.session.config.as_ref(), settings)),
            bindings: Default::default(),
            owner: Some(self.tx),
            reads: None,
            instance: &self.session.instance,
            snapshot,
        }
    }
}

impl Session {
    pub(super) fn environment<'a>(
        &'a self,
        tx: &'a engine::Transaction,
        settings: &AttemptSettings,
    ) -> Environment<'a> {
        Environment { session: self, tx, current: settings.snapshot(), transitions: None }
    }

    pub(super) fn search_path(&self) -> catalog::SearchPath<'_> {
        self.path_for(&self.settings)
    }

    pub(super) fn path_for<'a>(&'a self, settings: &'a super::SessionSettings) -> catalog::SearchPath<'a> {
        let temporary = self.temporary.get().or_else(|| self.worker.as_ref()?.temporary.as_ref());
        catalog::SearchPath::new(settings.search_path(), settings.current_user()).with_temporary(temporary)
    }

    pub(super) fn session_key(name: &[u8]) -> error::Result<Key> {
        let key = Key::named(name).ok_or_else(crate::diagnostic::unknown_variable)?;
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
    ) -> Vec<Vec<values::ScalarValue>> {
        use system_view::text;
        use values::ScalarValue;
        let snapshot = config.snapshot();
        Key::all()
            .map(|key| {
                let value = Self::effective_parameter(key, &snapshot.effective, settings, owner);
                let reset = if key.session() {
                    settings.reset_value(key)
                } else {
                    &value
                };
                vec![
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
                    key.bounds()
                        .map_or(ScalarValue::NULL, |(min, _)| text(min.to_string())),
                    key.bounds()
                        .map_or(ScalarValue::NULL, |(_, max)| text(max.to_string())),
                    key.choices().map_or(ScalarValue::NULL, |choices| {
                        text(sql_types::postgres::encode_text_array(
                            choices.iter().map(|s| s.to_string()),
                        ))
                    }),
                ]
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
                Key::all()
                    .map(|key| vec![text(key.name()), text(show(key)), text(key.description())])
                    .collect(),
            ));
        }
        let key = Key::named(name).ok_or_else(crate::diagnostic::unknown_variable)?;
        Ok((
            vec![column(key.name().as_bytes(), Oid::TEXT)],
            vec![vec![text(show(key))]],
        ))
    }

    pub(super) fn parameter_input(
        &self,
        key: Key,
        action: &parser::Node,
    ) -> error::Result<Option<variables::Value>> {
        let nodes = parser::setting_assignments(action);
        if nodes
            .first()
            .is_some_and(|n| n.kind() == parser::NodeKind::ParameterFromCurrent)
        {
            return Ok(Some(
                self.parameter(key, &self.config.snapshot().effective)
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
        let mut parts = Vec::new();
        for node in nodes {
            let name = std::str::from_utf8(node.as_text()).map_err(|_| sql_error::syntax())?;
            if key == Key::SearchPath
                && !(name.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'))
            {
                parts.push(format!(r#""{}""#, name.replace('"', r#""""#)));
            } else {
                parts.push(name.to_owned());
            }
        }
        let input = parts.join(", ");
        self.settings.parse(key, &input).map(Some).map_err(|error| {
            if key == Key::DebugParallelQuery {
                let mut report = sql_error::Diagnostic::error(
                    sql_error::SqlState::INVALID_PARAMETER_VALUE,
                    format!(r#"invalid value for parameter "{}": "{input}""#, key.name()),
                );
                report.hint = key.choices().map(|values| format!("Available values: {}.", values.join(", ")));
                report.into()
            } else {
                crate::diagnostic::configuration(error)
            }
        })
    }

    pub(super) fn alter_defaults(
        &mut self,
        database: Option<&[u8]>,
        role: Option<&[u8]>,
        action: &parser::Node,
    ) -> error::Result<()> {
        use parser::NodeKind;
        let database = database
            .map(std::str::from_utf8)
            .transpose()
            .map_err(|_| sql_error::syntax())?;
        let role = role
            .map(std::str::from_utf8)
            .transpose()
            .map_err(|_| sql_error::syntax())?
            .filter(|s| !s.eq_ignore_ascii_case("all"));
        let (key, value) = if action.kind() == NodeKind::ResetParameter
            && action.as_text().eq_ignore_ascii_case(b"all")
        {
            (None, None)
        } else {
            let key = Self::session_key(action.as_text())?;
            (
                Some(key.name()),
                self.parameter_input(key, action)?.map(|v| v.to_string()),
            )
        };
        self.with_settings_transaction(|session| {
            let tx = session.active.as_ref().ok_or_else(sql_error::invalid_row)?;
            if tx.is_read_only() {
                return Err(error::transaction::Failure::ReadOnly.into());
            }
            ::ddl::Ddl::in_transaction(session.instance.catalog()?, session.instance.engine().catalog_transaction(tx)).alter_defaults(
                database,
                role,
                key,
                value.as_deref(),
            )
        })
    }

    fn with_settings_transaction<T>(
        &mut self,
        operation: impl FnOnce(&mut Self) -> error::Result<T>,
    ) -> error::Result<T> {
        use super::TransactionCommand;
        let implicit = self.active.is_none() && self.autocommit();
        if self.active.is_none() {
            self.begin()?;
        }
        let result = operation(self);
        if implicit {
            self.transaction(if result.is_ok() {
                TransactionCommand::Commit
            } else {
                TransactionCommand::Rollback
            })?;
        }
        result
    }

    pub(super) fn existing_name<'a>(
        &'a self,
        source: TableReference<'a>,
    ) -> error::Result<catalog::TableName<'a>> {
        let tx = self.active.as_ref().ok_or_else(sql_error::invalid_row)?;
        self.lookup_name(tx, source)
    }

    pub(super) fn lookup_name<'a>(&'a self, tx: &engine::Transaction, source: TableReference<'a>)
        -> error::Result<catalog::TableName<'a>>
    {
        let name = table_name(source)?;
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        let resolver = self.instance.catalog()?.resolver(&snapshot);
        let relation = resolver
            .with_search_path(self.search_path())
            .relation(name)?;
        relation
            .map(|r| r.name())
            .ok_or_else(|| catalog::Error::TableNotFound.into())
    }
}
