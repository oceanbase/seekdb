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

//! Procedural functions in index keys. The interpreter needs a session and a
//! transaction, but the key must not depend on either: every call runs with
//! built-in settings, a fixed search path and no access to user objects.
use super::*;
use crate::temporal::DateOrder;
use binding::state::Parameters;
use binding::{TemporalConversionError, TemporalConverter, TemporalKind, TemporalValue};
use query::{Expr, Function, Query};
use sql_spi::Bind;
use sql_types::postgres::routines::SessionFunction;

fn element(ty: Oid) -> Oid {
    ty.as_builtin().and_then(Oid::array_element).unwrap_or(ty)
}

fn is_clock(ty: Oid) -> bool {
    matches!(ty, Oid::TIME | Oid::TIME_WITH_TIME_ZONE)
}

fn is_dated(ty: Oid) -> bool {
    matches!(
        ty,
        Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ | Oid::INTERVAL
    )
}

// These conversions read DateStyle, IntervalStyle or TimeZone, or accept a word
// such as 'now'. Both can differ between two statements that touch the same row.
fn is_mutable_conversion(input: &Expr, source: Oid, target: Oid) -> bool {
    let (source, target) = (element(source), element(target));
    let text = |ty| {
        matches!(
            ty,
            Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR | Oid::NAME | Oid::CHAR | Oid::UNKNOWN
        )
    };
    let from_text = text(source) && (is_dated(target) || is_clock(target));
    if !input.uses_parameter() {
        // Default settings convert a constant, so only its words can vary.
        return from_text
            && match input {
                Expr::Null => false,
                Expr::Literal(literal) => names_relative_time(&literal.bytes),
                _ => true,
            };
    }
    from_text
        || is_dated(source) && text(target)
        || source == Oid::TIMESTAMPTZ
            && (is_clock(target) || matches!(target, Oid::DATE | Oid::TIMESTAMP))
        || target == Oid::TIMESTAMPTZ && matches!(source, Oid::DATE | Oid::TIMESTAMP)
        || source == Oid::TIME && target == Oid::TIME_WITH_TIME_ZONE
}

// Analysis resolves these words, so a stored key would depend on the time of
// the call that computed it.
fn names_relative_time(literal: &[u8]) -> bool {
    let literal = literal.to_ascii_lowercase();
    ["now", "today", "tomorrow", "yesterday"]
        .iter()
        .any(|word| {
            literal
                .windows(word.len())
                .any(|part| part == word.as_bytes())
        })
}

/// Converts the constants of a function body and refuses relative times.
struct FixedConstants(crate::temporal::Input);

impl TemporalConverter for FixedConstants {
    fn has_zone_history(&self) -> bool {
        self.0.has_zone_history()
    }

    fn date_order(&self) -> DateOrder {
        self.0.date_order()
    }

    fn convert(
        &self,
        kind: TemporalKind,
        text: &[u8],
    ) -> Result<TemporalValue, TemporalConversionError> {
        self.0.convert(kind, text)
    }

    fn input(&self, text: &str, target: &SqlType) -> error::Result<Option<Box<[u8]>>> {
        let ty = element(target.oid());
        if (is_dated(ty) || is_clock(ty)) && names_relative_time(text.as_bytes()) {
            return Err(mutable());
        }
        self.0.input(text, target)
    }
}

fn unsupported(form: &str) -> error::Error {
    Diagnostic::error(
        SqlState::FEATURE_NOT_SUPPORTED,
        format!("index maintenance does not support {form}"),
    )
    .into()
}

fn mutable() -> error::Error {
    Diagnostic::error(
        SqlState::INVALID_OBJECT_DEFINITION,
        "functions in index expression must be marked IMMUTABLE",
    )
    .into()
}

fn check_expression(value: &Expr) -> error::Result<()> {
    if value.contains_aggregate() || value.contains_window() || value.contains_set_returning_call()
    {
        return Err(unsupported("aggregate, window or set-returning functions"));
    }
    if value.exceeds_volatility(Volatility::Immutable) {
        return Err(mutable());
    }
    check_calls(value)
}

fn check_calls(value: &Expr) -> error::Result<()> {
    let builtin = |oid: Oid| oid < Oid::FIRST_USER;
    let call = match value {
        Expr::UserVariable(_) => return Err(unsupported("user variables")),
        Expr::Call { sql: Some(_), .. } => {
            return Err(unsupported("calls to user-defined functions"));
        }
        Expr::Call {
            function,
            operands,
            return_type,
            ..
        } => Some((function, operands, return_type)),
        _ => None,
    };
    if value.try_return_type().is_some_and(|ty| !builtin(ty.oid()))
        || matches!(call, Some((Function::Procedure(p), ..)) if !builtin(p.oid) || p.operator.is_some_and(|oid| !builtin(oid)))
    {
        return Err(unsupported("user-defined types and operators"));
    }
    if value
        .try_return_type()
        .is_some_and(|ty| ty.oid() == Oid::RECORD)
    {
        return Err(unsupported("row values"));
    }
    if let Some((
        Function::Cast | Function::AssignmentCast | Function::CatalogCast { .. },
        operands,
        target,
    )) = call
    {
        if operands.iter().any(|input| {
            let source = input.sql_type().map_or(Oid::UNKNOWN, |ty| ty.oid());
            is_mutable_conversion(input, source, target.oid())
        }) {
            return Err(mutable());
        }
    }
    let mut result = Ok(());
    value.any_child(|child| {
        result = check_calls(child);
        result.is_err()
    });
    result
}

// Checked before name resolution, which would report a missing relation because
// the index search path does not include the schema of the function.
fn reads_rows(select: &parser::Node) -> bool {
    select.as_query().is_none_or(|query| {
        !query.sources().is_empty()
            || query
                .projections()
                .any(|item| item.node().contains_subquery())
    })
}

fn check_query(query: &Query<'_>) -> error::Result<()> {
    if !query.relations.is_empty()
        || !query.subqueries.is_empty()
        || !query.common_tables.is_empty()
        || query.set.is_some()
    {
        return Err(unsupported("queries on tables or subqueries"));
    }
    let mut result = Ok(());
    query.visit_expressions(&mut |value| {
        if result.is_ok() {
            result = check_expression(value);
        }
    });
    result
}

impl Invocation<'_, '_> {
    pub(super) fn check_expression(
        &self,
        source: &[u8],
        bind: Bind<'_>,
        destination: Option<Oid>,
    ) -> error::Result<SqlType> {
        let env = self.environment();
        let access = self.query_access(&env)?;
        let (parsed, args, _) = self.bind(&access, source, bind, false, false)?;
        let crate::Statement::Select {
            query,
            explain: None,
        } = parsed.classify()?
        else {
            return Err(unsupported("SQL statements"));
        };
        if reads_rows(query.node) {
            return Err(unsupported("queries on tables or subqueries"));
        }
        let resolver = access.resolver()?;
        let settings = access.settings.ok_or_else(sql_error::unsupported)?.1;
        let constants = FixedConstants(crate::temporal::Input::new(settings, 0));
        let purpose =
            crate::select::SelectPurpose::Execute(Parameters::Bound(&args.types, &constants));
        let analyzed = crate::select::analyze_select(resolver, b"", query, purpose, || Ok(&access))
            .map_err(|error| parsed.locate(error))?;
        check_query(&analyzed.query)?;
        let [column] = analyzed.query.projection.as_slice() else {
            return Err(unsupported("row values"));
        };
        let value = &column.expression;
        let ty = value.sql_type().unwrap_or_else(|| Oid::UNKNOWN.sql_type());
        if let Some(target) = destination.filter(|&target| target != ty.oid()) {
            let binder = binding::state::Binder::simple(resolver);
            if binding::can_assign(&binder, ty.oid(), target)? {
                check_expression(&binding::assignment_expression(
                    &binder,
                    value.clone(),
                    target.sql_type(),
                )?)?;
            }
            if is_mutable_conversion(value, ty.oid(), target) {
                return Err(mutable());
            }
        }
        Ok(ty)
    }
}

impl Session {
    /// Index expressions run as the given role, or as the current one.
    fn with_index_settings<T>(
        &self,
        tx: &engine::Transaction,
        snapshot: Option<&engine::Snapshot>,
        role: Option<&str>,
        run: impl FnOnce(&Access<'_>, &functions::AttemptSettings) -> error::Result<T>,
    ) -> error::Result<T> {
        let run = || {
            self.restricted_operation(|| {
                let mut settings = variables::SessionSettings::inherit(Default::default())
                    .with_execution_identity(self.execution_settings());
                let path =
                    variables::Value::Text(sql_types::postgres::MAINTENANCE_SEARCH_PATH.into());
                settings.assign(variables::Key::SearchPath, Some(path), true, true);
                let settings = functions::AttemptSettings::new(Some(Box::new(settings)));
                let env = self.environment(tx, &settings);
                let access = match snapshot {
                    Some(snapshot) => env.access_at(snapshot.clone()),
                    None => env.access()?,
                };
                run(&access, &settings)
            })
        };
        let Some(name) = role.filter(|name| *name != self.execution_settings().current_user())
        else {
            return run();
        };
        let snapshot = self.instance.engine().catalog_snapshot(tx)?;
        let role = self.instance.catalog()?.resolver(&snapshot).role_id(name)?;
        self.with_execution_role(tx, role, run)
    }

    /// Lend the interpreter to index maintenance. A write reads the function
    /// from the snapshot that resolved the index. DDL reads its own changes.
    pub(crate) fn index_calls<'a>(
        &'a self,
        tx: &'a engine::Transaction,
        snapshot: Option<&'a engine::Snapshot>,
    ) -> impl Fn(Option<&str>, SessionFunction, &[ScalarValue]) -> error::Result<ScalarValue> + 'a
    {
        move |role, function, args| {
            let SessionFunction::Stored(call) = function else {
                return Err(sql_error::unsupported());
            };
            self.with_index_settings(tx, snapshot, role, |access, settings| {
                self.invoke_language(
                    call.language,
                    access,
                    call.oid,
                    call.types,
                    args,
                    None,
                    None,
                    settings,
                )
            })
        }
    }

    /// Reject a function whose stored keys could become wrong or whose body
    /// needs more than the evaluation of built-in immutable expressions.
    pub(in crate::session::ddl) fn check_index_routine(
        &self,
        tx: &engine::Transaction,
        oid: Oid,
    ) -> error::Result<()> {
        self.with_index_settings(tx, None, None, |access, settings| {
            let resolver = access.resolver()?;
            let signature = resolver.object_name(Oid::REGPROCEDURE, oid)?;
            self.check_index_body(tx, access, settings, oid, &signature)
                .map_err(|error| {
                    spi::annotate(error, |report| {
                        if report.state == SqlState::FEATURE_NOT_SUPPORTED {
                            let reason = std::mem::replace(
                                &mut report.message,
                                format!(
                                    "function {signature} cannot be used in an index expression"
                                ),
                            );
                            let mut rest = reason.chars();
                            report.detail = rest
                                .next()
                                .map(|first| format!("{}{}.", first.to_uppercase(), rest.as_str()));
                        }
                    })
                })
        })
    }

    fn check_index_body(
        &self,
        tx: &engine::Transaction,
        access: &Access<'_>,
        settings: &functions::AttemptSettings,
        oid: Oid,
        signature: &str,
    ) -> error::Result<()> {
        let resolver = access.resolver()?;
        let block = resolver.block_function(oid)?;
        let def = &block.definition;
        let query::FunctionBody::Block {
            outputs, bindings, ..
        } = &def.body
        else {
            return Err(unsupported("this function body"));
        };
        if def.volatility != Volatility::Immutable {
            return Err(mutable());
        }
        if block.definer {
            return Err(unsupported("SECURITY DEFINER functions"));
        }
        if !block.config.is_empty() {
            return Err(unsupported("functions with SET clauses"));
        }
        if def.returns_set || !outputs.is_empty() {
            return Err(unsupported("set-returning functions or OUT parameters"));
        }
        self.with_block_depth(|| {
            let handler = self.instance.languages.handler(def.language)?;
            let probe = self.cancellation_probe();
            let mut notices = Notices::default();
            let host = Invocation {
                session: self,
                tx,
                transactions: None,
                routine: oid,
                records: &RefCell::default(),
                run: spi::Run {
                    control: self.read_control(&probe, &self.instance.active_workers),
                    settings,
                },
                pending: RefCell::new(None),
                notices: RefCell::new(&mut notices),
                transitions: Vec::new(),
                caller_snapshot: Some(&access.snapshot),
            };
            let _entry = self.enter_language(handler, signature);
            handler.check_stored(
                &host,
                &Call {
                    oid,
                    signature,
                    types: &Schema(resolver),
                    arguments: &vec![ScalarValue::NULL; def.args.len()],
                    definition: Definition {
                        name: &block.name,
                        source: block.source.as_bytes(),
                        names: &block.names,
                        args: &def.args,
                        result: &def.result,
                        returns_set: false,
                        outputs,
                        bindings,
                    },
                },
            )
        })
    }
}
