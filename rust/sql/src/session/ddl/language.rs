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

//! Session-side adapter for statically linked procedural languages.
mod cursor;
mod host;
mod statement;
mod transaction;
mod trigger;
mod types;

use super::{invocation::InvocationSettings, Notices, Session};
use crate::rows::{DeferredChecks, CommonRows};
use crate::session::{functions, parse, spi, Access, Parameters};
pub(super) use host::setting;
use sql_error::{Diagnostic, SqlState};
use sql_spi::{Call, Definition, Language, Row, Set};
use sql_types::{
    postgres::routines::{RoutineLanguage, Volatility},
    Oid, SqlType,
};
use std::cell::RefCell;
pub(super) use types::Schema;
use values::ScalarValue;

pub(super) fn stack_bounds() -> parser::StackBounds {
    parser::StackBounds::with_remaining(stacker::remaining_stack().unwrap_or(1024 * 1024))
}

struct Invocation<'a, 'tx> {
    session: &'a Session,
    tx: &'tx engine::Transaction,
    routine: Oid,
    records: &'a RefCell<crate::session::record::RoutineRecords>,
    transactions: Option<&'a transaction::Transactions>,
    run: spi::Run<'a>,
    pending: RefCell<Option<&'a mut DeferredChecks>>,
    notices: RefCell<&'a mut Notices>,
    transitions: Vec<CommonRows>,
    caller_snapshot: Option<&'a engine::Snapshot>,
}

struct StackEntry<'a>(&'a Session);
impl Drop for StackEntry<'_> {
    fn drop(&mut self) {
        self.0.routine_stack.borrow_mut().pop();
    }
}

impl Session {
    fn enter_language(&self, language: &'static dyn Language, signature: &str) -> StackEntry<'_> {
        self.routine_stack
            .borrow_mut()
            .push(crate::session::RoutineLocation {
                language,
                signature: signature.to_owned(),
                line: 0,
                label: "statement block",
            });
        StackEntry(self)
    }

    fn with_block_depth<T>(&self, run: impl FnOnce() -> error::Result<T>) -> error::Result<T> {
        Self::with_routine_depth(&self.block_depth, run)
    }

    pub(in crate::session) fn invoke_language(
        &self,
        language: RoutineLanguage,
        access: &Access<'_>,
        oid: Oid,
        polymorphic: sql_types::postgres::polymorphic::PolymorphicTypes,
        args: &[ScalarValue],
        set: Option<(Set<'_>, &mut Vec<Row>)>,
        pending: Option<&mut crate::rows::DeferredChecks>,
        settings: &functions::AttemptSettings,
    ) -> error::Result<ScalarValue> {
        self.with_block_depth(|| {
            let owner = access.owner.ok_or_else(sql_error::unsupported)?;
            let current = settings.borrow().clone();
            let caller = access.settings.map_or(self.execution_settings(), |(_, settings)| settings);
            let caller = current.as_deref().unwrap_or(caller);
            let path = self.path_for(caller);
            let resolver = access.resolver()?.with_search_path(path);
            let name = resolver.function_scan_name(oid, false)?;
            let block = resolver.block_function(oid)?;
            let frame = if block.definer || !block.config.is_empty() {
                InvocationSettings::function(settings, self.function_parameters(access, &block, caller)?)
            } else {
                InvocationSettings::Shared(settings)
            };
            let catalog::BlockFunction { source, names, definition: mut def, role, .. } = block;
            if def.language != language {
                return Err(catalog::Error::InvalidCatalog.into());
            }
            let signature = resolver.object_name(Oid::REGPROCEDURE, oid)?;
            if polymorphic != Default::default() {
                std::sync::Arc::make_mut(&mut def)
                    .specialize(polymorphic, |oid| resolver.function_type(oid))?;
            }
            let types = &def.args;
            let (outputs, bindings) = match &def.body {
                query::FunctionBody::Block {
                    outputs, bindings, ..
                } if !def.result.is_composite() => (outputs.as_slice(), bindings.as_slice()),
                _ => (&[][..], &[][..]),
            };

            let handler = self.instance.languages.handler(language)?;
            let mut notices = Notices::default();
            let probe = self.cancellation_probe();
            let host = Invocation {
                session: self,
                tx: owner,
                transactions: None,
                routine: oid,
                records: &self.routine_records,
                run: spi::Run {
                    control: self.read_control(&probe, &self.instance.active_workers),
                    settings: frame.changes(),
                },
                pending: RefCell::new(pending),
                notices: RefCell::new(&mut notices),
                transitions: Vec::new(),
                caller_snapshot: (def.volatility != Volatility::Volatile).then_some(&access.snapshot),
            };
            let _entry = self.enter_language(handler, &signature);
            let result = self.with_routine_role(owner, role, block.definer, || handler.call(
                &host,
                sql_spi::Invocation::Function(
                    Call {
                        oid,
                        signature: &signature,
                        types: &Schema(resolver),
                        arguments: args,
                        definition: Definition {
                            name: &name,
                            source: source.as_bytes(),
                            names: &names,
                            args: types,
                            result: &def.result,
                            returns_set: def.returns_set,
                            outputs,
                            bindings,
                        },
                    },
                    set,
                ),
            ));
            self.notices.borrow_mut().extend(notices.0);
            let sql_spi::Returned::Value(value) = result? else {
                return Err(sql_error::invalid_row());
            };
            frame.finish()?;
            Ok(value)
        })
    }

    pub(super) fn run_inline(
        &self,
        tx: &engine::Transaction,
        language: Option<&[u8]>,
        source: &[u8],
        notices: &mut Notices,
        settings: &functions::AttemptSettings,
        pending: &mut DeferredChecks,
    ) -> error::Result<()> {
        self.run_inline_body(tx, (language, source), notices, settings, pending, None)
    }

    fn run_inline_body(
        &self,
        tx: &engine::Transaction,
        (language, source): (Option<&[u8]>, &[u8]),
        notices: &mut Notices,
        settings: &functions::AttemptSettings,
        pending: &mut DeferredChecks,
        transactions: Option<&transaction::Transactions>,
    ) -> error::Result<()> {
        let handler = match language {
            Some(name) => {
                let env = self.environment(tx, settings);
                self.instance
                    .languages
                    .resolve(env.access()?.resolver()?, name)?
            }
            None => self.instance.languages.default_handler()?,
        };
        let probe = self.cancellation_probe();
        let host = Invocation {
            session: self,
            tx,
            routine: Oid::INVALID,
            records: &RefCell::default(),
            transactions,
            run: spi::Run {
                control: self.read_control(&probe, &self.instance.active_workers),
                settings,
            },
            pending: RefCell::new(Some(pending)),
            notices: RefCell::new(notices),
            transitions: Vec::new(),
            caller_snapshot: None,
        };
        let _entry = self.enter_language(handler, "inline_code_block");
        handler.inline(&host, source)
    }

    /// Evaluate an eligible PL/pgSQL scalar function during index build or maintenance.
    /// Runs under SECURITY_RESTRICTED_OPERATION and the fixed maintenance search_path
    /// with a read-only snapshot and no deferred write queue.
    pub(crate) fn index_call(
        &self,
        tx: &engine::Transaction,
        snapshot: Option<&engine::Snapshot>,
        function: sql_types::postgres::routines::SessionFunction,
        args: &[ScalarValue],
    ) -> error::Result<ScalarValue> {
        let sql_types::postgres::routines::SessionFunction::Stored(call) = function else {
            return Err(sql_error::unsupported());
        };
        if call.language
            != RoutineLanguage::Procedural(sql_types::postgres::routines::PLPGSQL_LANGUAGE)
        {
            return Err(sql_error::unsupported());
        }
        self.restricted_operation(|| {
            let mut settings = self.execution_settings().clone();
            let path = variables::Value::Text(sql_types::postgres::MAINTENANCE_SEARCH_PATH.into());
            settings.assign(variables::Key::SearchPath, Some(path), true, true);
            let snapshot = match snapshot {
                Some(snapshot) => snapshot.clone(),
                None => self.instance.engine().catalog_snapshot(tx)?,
            };
            let access = Access {
                path: self.path_for(&settings),
                settings: Some((self.config.as_ref(), &settings)),
                snapshot,
                ..self.access_for(Some(tx), None)?
            };
            let attempt = RefCell::new(Some(Box::new(settings.clone())));
            self.invoke_language(
                call.language,
                &access,
                call.oid,
                call.types,
                args,
                None,
                None,
                &attempt,
            )
        })
    }

    /// Validate that an existing PL/pgSQL block function is eligible for expression indexes.
    pub(super) fn validate_index_plpgsql(
        &self,
        resolver: catalog::Resolver<'_, '_>,
        oid: Oid,
    ) -> error::Result<bool> {
        let block = resolver.block_function(oid)?;
        if block.definer
            || !block.config.is_empty()
            || block.definition.volatility != Volatility::Immutable
            || block.definition.returns_set
            || block.definition.language
                != RoutineLanguage::Procedural(sql_types::postgres::routines::PLPGSQL_LANGUAGE)
        {
            return Ok(false);
        }
        match &block.definition.body {
            query::FunctionBody::Block {
                outputs, bindings, ..
            } => {
                if !outputs.is_empty() || !bindings.is_empty() {
                    return Ok(false);
                }
            }
            query::FunctionBody::Expression(_) => {}
            _ => return Ok(false),
        }
        self.validate_index_plpgsql_body(
            resolver,
            Definition {
                name: &block.name,
                source: block.source.as_bytes(),
                names: &block.names,
                args: &block.definition.args,
                result: &block.definition.result,
                returns_set: false,
                outputs: &[],
                bindings: &[],
            },
        )
    }

    /// Single source of truth for validating whether a PL/pgSQL scalar function
    /// body is pure, deterministic, setting-independent, and safe for expression indexes.
    pub(super) fn validate_index_plpgsql_body(
        &self,
        resolver: catalog::Resolver<'_, '_>,
        definition: Definition<'_>,
    ) -> error::Result<bool> {
        let handler = self.instance.languages.handler(RoutineLanguage::Procedural(
            sql_types::postgres::routines::PLPGSQL_LANGUAGE,
        ))?;
        let mut settings = self.execution_settings().clone();
        let path = variables::Value::Text(sql_types::postgres::MAINTENANCE_SEARCH_PATH.into());
        settings.assign(variables::Key::SearchPath, Some(path), true, true);
        let restricted = resolver.with_search_path(self.path_for(&settings));
        let mut body = match handler.index_expressions(&Schema(restricted), definition) {
            Ok(Some(body)) => body,
            Ok(None) => return Ok(false),
            Err(error)
                if error.is::<sql_error::Diagnostic>()
                    || error.is::<sql_error::LocatedDiagnostic>() =>
            {
                return Ok(false);
            }
            Err(error) => return Err(error),
        };
        let compile = Session::compile_settings_for(&settings);
        let context = compile.binding(b"", false);
        let is_user_call = |expr: &query::Expr| -> bool {
            fn walk(expr: &query::Expr) -> bool {
                matches!(expr, query::Expr::Call { sql: Some(_), .. }) || expr.any_child(walk)
            }
            walk(expr)
        };
        for stmt in body.statements {
            let Ok(mut parsed) = parse(&stmt.sql, compile) else {
                return Ok(false);
            };
            let mut param_slots = Vec::<usize>::new();
            let mut unresolved = false;
            let Ok(ids) = parsed.bind_external_parameters(
                sql_types::query::NameConflict::PreferParameter,
                |path| {
                    let found = match path {
                        [name] => stmt
                            .bindings
                            .iter()
                            .find(|(_, n, _)| n == name)
                            .map(|(_, _, slot)| *slot),
                        [label, name] => stmt
                            .bindings
                            .iter()
                            .find(|(l, n, _)| l.as_deref() == Some(*label) && n == name)
                            .map(|(_, _, slot)| *slot),
                        _ => None,
                    };
                    let slot = found?;
                    if let Some(pos) = param_slots.iter().position(|&s| s == slot) {
                        return Some(pos);
                    }
                    let pos = param_slots.len();
                    param_slots.push(slot);
                    Some(pos)
                },
            ) else {
                return Ok(false);
            };
            let mut param_types = Vec::with_capacity(ids.len());
            for id in ids {
                let Some(slot) = param_slots.get(id).copied() else {
                    unresolved = true;
                    break;
                };
                match body.types.get(slot).and_then(Option::as_ref) {
                    Some(ty) => param_types.push(Some(ty.clone())),
                    None => {
                        unresolved = true;
                        break;
                    }
                }
            }
            if unresolved {
                return Ok(false);
            }
            let Ok(crate::Statement::Select {
                query,
                explain: None,
            }) = parsed.classify()
            else {
                return Ok(false);
            };
            if query.node.kind() != parser::NodeKind::Select {
                return Ok(false);
            }
            let Some(select) = query.node.as_query() else {
                return Ok(false);
            };
            if !select.has_only_projection_source_filter()
                || select.values_list()
                || !select.sources().is_empty()
                || select
                    .projections()
                    .any(|item| item.expression().as_node().contains_subquery())
                || select
                    .filter()
                    .is_some_and(|filter| filter.as_node().contains_subquery())
            {
                return Ok(false);
            }
            let binder = binding::state::Binder::new(
                restricted,
                binding::state::Parameters::Prepared(&param_types),
            );
            let mut projected: Vec<(bool, Option<SqlType>)> = Vec::new();
            for item in select.projections() {
                let node = item.expression().as_node();
                if node.wildcard_path().is_some() || !is_search_path_invariant(node) {
                    return Ok(false);
                }
                let Ok(expr) = binding::bind_scalar_expression(
                    node,
                    context,
                    &binder,
                    binding::ScalarUse::ExecuteArgument,
                ) else {
                    return Ok(false);
                };
                if expr.contains_set_returning_call()
                    || expr.exceeds_volatility(Volatility::Immutable)
                    || expr.has_setting_sensitive_cast()
                    || is_user_call(&expr)
                {
                    return Ok(false);
                }
                projected.push((
                    matches!(expr, query::Expr::Null),
                    expr.try_return_type().cloned(),
                ));
            }
            if let Some(filter) = select.filter() {
                let filter_node = filter.as_node();
                if !is_search_path_invariant(filter_node) {
                    return Ok(false);
                }
                let Ok(expr) = binding::bind_scalar_expression(
                    filter_node,
                    context,
                    &binder,
                    binding::ScalarUse::ExecuteArgument,
                ) else {
                    return Ok(false);
                };
                if expr.contains_set_returning_call()
                    || expr.exceeds_volatility(Volatility::Immutable)
                    || expr.has_setting_sensitive_cast()
                    || is_user_call(&expr)
                {
                    return Ok(false);
                }
            }
            let check_conversion = |(is_null, src): &(bool, Option<SqlType>), dst: &SqlType| {
                if *is_null {
                    return true;
                }
                match (
                    src.as_ref().and_then(|ty| ty.base_type().builtin()),
                    dst.base_type().builtin(),
                ) {
                    (Some(src), Some(dst)) => !query::is_setting_sensitive_type_pair(src, dst),
                    _ => true,
                }
            };
            match &stmt.target {
                sql_spi::IndexTarget::None => {}
                sql_spi::IndexTarget::Scalar(dst) => {
                    let [item] = projected.as_slice() else {
                        return Ok(false);
                    };
                    if !check_conversion(item, dst) {
                        return Ok(false);
                    }
                }
                sql_spi::IndexTarget::Into(dsts) => {
                    if projected.len() != dsts.len() {
                        return Ok(false);
                    }
                    for (item, dst) in projected.iter().zip(dsts) {
                        if !check_conversion(item, dst) {
                            return Ok(false);
                        }
                    }
                }
            }
            if let Some(slot) = stmt.defines_slot {
                let [(_, Some(ty))] = projected.as_slice() else {
                    return Ok(false);
                };
                body.types[slot] = Some(ty.clone());
            }
        }
        Ok(true)
    }
}

/// Verify that a parsed SQL expression has no search_path-dependent function,
/// field-notation routine, cast type, or non-pg_catalog operator references.
fn is_search_path_invariant(root: &parser::Node) -> bool {
    for node in root.expression_nodes() {
        if node.kind() == parser::NodeKind::FieldSelect {
            return false;
        }
        if let Some(syntax) = node.function_syntax() {
            let special_form = syntax.qualifiers.is_empty()
                && !syntax.quoted
                && matches!(syntax.name, "coalesce" | "nullif" | "greatest" | "least");
            let catalog_qualified = matches!(
                syntax.qualifiers,
                [ns] if ns.as_text().eq_ignore_ascii_case(b"pg_catalog")
            );
            if !special_form && !catalog_qualified {
                return false;
            }
        }
        if node.kind() == parser::NodeKind::CastType
            && !node
                .cast_type_schema()
                .is_some_and(|ns| ns.eq_ignore_ascii_case("pg_catalog"))
        {
            return false;
        }
        if let Some((schema, _, _)) = node.qualified_operator() {
            if !schema.eq_ignore_ascii_case("pg_catalog") {
                return false;
            }
        }
    }
    true
}
