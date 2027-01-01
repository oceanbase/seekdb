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

use super::*;
use crate::session::environment::Environment;
use sql_spi::{Diagnostics, Host, Types};

impl Invocation<'_, '_> {
    pub(super) fn environment(&self) -> Environment<'_> {
        let mut env = self
            .session
            .environment(self.tx, self.run.settings);
        env.restarted = self
            .transactions
            .and_then(|state| state.current.borrow().clone());
        env.transitions = &self.transitions;
        env
    }
}

impl Diagnostics for Invocation<'_, '_> {
    fn notice(&self, report: Diagnostic) {
        let notice: crate::Notice = report.into();
        let current = self.run.settings.borrow();
        let active = current
            .as_deref()
            .unwrap_or_else(|| self.session.execution_settings());
        if Session::notice_enabled(active, notice.severity) {
            self.session.notices.borrow_mut().push(notice);
        }
    }

    fn diagnostic(&self, error: error::Error) -> error::Result<Diagnostic> {
        if self.session.is_terminated() {
            return Err(Diagnostic::admin_shutdown().into());
        }
        if engine::transaction_failure(&error).is_some() {
            return Err(error);
        }
        Ok(crate::into_diagnostic(error).map_err(crate::OutputError)?)
    }

    fn location(&self, line: usize, statement: &'static str) {
        if let Some(current) = self.session.routine_stack.borrow_mut().last_mut() {
            current.line = line;
            current.label = statement;
        }
    }

    fn context(&self) -> String {
        self.session
            .routine_stack
            .borrow()
            .iter()
            .rev()
            .map(|p| p.language.context(&p.signature, p.line, p.label))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

pub(in crate::session::ddl) fn setting(
    settings: &variables::SessionSettings,
    name: &str,
) -> Option<sql_spi::Setting> {
    match settings.get(variables::Key::named(name.as_bytes())?)? {
        variables::Value::Text(s) => Some(sql_spi::Setting::Text(s.clone())),
        variables::Value::Bool(b) => Some(sql_spi::Setting::Bool(*b)),
        _ => None,
    }
}

impl Host for Invocation<'_, '_> {
    fn nested(&self, body: &mut dyn FnMut() -> error::Result<()>) -> error::Result<()> {
        self.session.with_block_depth(body)
    }
    fn types(&self) -> &dyn Types {
        self
    }
    fn check(&self) -> error::Result<()> {
        Ok(self.run.control.check()?)
    }
    fn setting(&self, name: &str) -> Option<sql_spi::Setting> {
        setting(self.environment().settings(), name)
    }
    fn assign_element(
        &self,
        array: &ScalarValue,
        ty: Oid,
        indices: Row,
        value: ScalarValue,
    ) -> error::Result<ScalarValue> {
        Ok(physical_expr::assign_array(
            array,
            ty,
            engine::MAX_ROW_BYTES,
            std::iter::once(Ok((indices, value))),
        )?)
    }

    fn check_domain(&self, domain: Oid, value: &ScalarValue) -> error::Result<()> {
        let env = self.environment();
        let access = env.access()?;
        let checks = RefCell::default();
        let calls = functions::Calls::new(self.session, &access).with_checks(&checks);
        for check in access.resolver()?.domain_input_checks(domain)? {
            check.verify_with_calls("", std::slice::from_ref(value), None, &|f, args| {
                calls.invoke(f, args)
            })?;
        }
        if let Some(pending) = self.pending.borrow_mut().as_deref_mut() {
            pending.append(checks.into_inner());
        }
        Ok(())
    }

    fn assign(
        &self,
        source: Oid,
        target: Oid,
        value: &ScalarValue,
    ) -> error::Result<Option<ScalarValue>> {
        let env = self.environment();
        let access = env.access()?;
        let resolver = access.resolver()?;
        let catalog = binding::state::Binder::simple(resolver);
        if !binding::can_assign(&catalog, source, target)? {
            return Ok(None);
        }
        let result =
            spi::assignment(self.session, &access, source, target, value).map_err(|error| {
                let function = resolver
                    .cast(source, target)
                    .ok()
                    .flatten()
                    .and_then(|cast| cast.sql_function());
                let Some(name) = function.and_then(|oid| resolver.function_label(oid).ok()) else {
                    return error;
                };
                spi::annotate(error, |report| {
                    spi::add_context(report, format!(r#"SQL function "{name}" statement 1"#));
                })
            })?;
        Ok(Some(result))
    }

    fn end_transaction(&self, commit: bool, chain: bool) -> error::Result<()> {
        self.finish_transaction(commit, chain)
    }

    fn subtransaction(&self, body: &mut dyn FnMut() -> error::Result<()>) -> error::Result<()> {
        let engine = self.session.instance.engine();
        let env = self.environment();
        let tx = env.transaction();
        let saved = self.run.settings.borrow().clone();
        let mark = self.session.portals.mark();
        // Drop all RefCell borrows before entering the language recursively.
        let constraints = &self.session.activity.constraints;
        let deferred = self.pending.borrow().as_deref()
            .map(|checks| checks.checkpoint(constraints));
        let session_records = &self.session.routine_records;
        let records = session_records.borrow().checkpoint();
        let local = (!std::ptr::eq(self.records, session_records))
            .then(|| self.records.borrow().checkpoint());
        let prior = self.transactions.map(|state| state.atomic.replace(true));
        let result = engine.with_savepoint(tx, body);
        if let (Some(state), Some(prior)) = (self.transactions, prior) {
            state.atomic.set(prior);
        }
        if result.is_err() {
            if let Some(local) = local {
                self.records.borrow_mut().restore(&local);
            }
            session_records.borrow_mut().restore(&records);
            if let (Some(point), Some(checks)) = (deferred, self.pending.borrow_mut().as_deref_mut()) {
                checks.rollback_to(&point, constraints);
            }
            self.session.portals.rollback(mark);
            self.run.settings.replace(saved);
        }
        result
    }
}
