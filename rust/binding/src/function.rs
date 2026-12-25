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

//! Bind PostgreSQL calls by their visible signature. The same name can refer
//! to different kinds of procedures at different argument types.

use crate::overload::{self, BoundCall};
use crate::scalar::{ExpressionScope, OperandInput, MAX_EXPRESSION_DEPTH};
use crate::window::WindowSpecInput;
use crate::tail::SortInput;
use crate::{BindingCatalog, BindingContext, ColumnScope, Expr, Namespace};
use catalog_types::ColumnWidth;
use parser::{expression::FunctionSyntax, AggregateQuantifier, NodeKind};
use sql_error::{Diagnostic, SqlState};

mod ordered_set;

pub(crate) struct CallInput<'sql> {
    within: Option<(usize, bool)>,
    offset: Option<usize>,
    pub(super) schema: Option<&'sql str>,
    pub(super) source: &'sql [parser::Node],
    pub(super) name: &'sql str,
    arguments: Vec<OperandInput<'sql>>,
    filter: Option<Box<OperandInput<'sql>>>,
    filter_offset: usize,
    grouping: bool,
    pub(super) at_local: bool,
    order: Vec<SortInput<OperandInput<'sql>>>,
    star: bool,
    distinct: bool,
    ignore_nulls: Option<bool>,
    window: Option<WindowSpecInput<'sql>>,
}

impl OperandInput<'_> {
    pub(super) fn call_offset(&self) -> Option<usize> {
        match self {
            Self::Call(call) => call.offset,
            _ => None,
        }
    }
}

impl<'sql> CallInput<'sql> {
    pub(super) fn keyword(name: &'sql str) -> Self {
        Self {
            offset: None,
            within: None,
            schema: None,
            source: &[],
            name,
            arguments: vec![],
            filter: None,
            filter_offset: 0,
            grouping: false,
            at_local: false,
            order: vec![],
            star: false,
            distinct: false,
            ignore_nulls: None,
            window: None,
        }
    }

    pub(super) fn read(
        syntax: FunctionSyntax<'sql>,
        offset: usize,
        context: BindingContext<'_>,
        depth: usize,
    ) -> Option<OperandInput<'sql>> {
        if depth >= MAX_EXPRESSION_DEPTH {
            return None;
        }
        let schema = match syntax.qualifiers {
            [] if syntax.at_local => Some("pg_catalog"),
            [] => None,
            [schema] => Some(std::str::from_utf8(schema.as_text()).ok()?),
            _ => return None,
        };
        let window = match syntax.window {
            Some(spec) => Some(WindowSpecInput::read(spec, context, depth + 1, false)?),
            None => None,
        };
        let order = syntax.order().map(|key| {
            let operand = OperandInput::read_operand(key.expression, context, depth + 1)?;
            Some(SortInput::new(operand, &key, context))
        }).collect::<Option<Vec<_>>>()?;
        let star = matches!(syntax.arguments, [arg] if arg.kind() == NodeKind::Star);
        // COALESCE and NULLIF are SQL syntax with special evaluation rules.
        let plain = schema.is_none() && syntax.ignore_nulls.is_none()
            && syntax.arguments.last().is_none_or(|arg| arg.variadic_argument().is_none())
            && syntax.filter.is_none()
            && !syntax.quoted
            && !star
            && window.is_none()
            && order.is_empty()
            && syntax.quantifier == AggregateQuantifier::Default;
        let grouping = plain && syntax.name == "grouping";
        // A GROUPING argument may belong to an outer grouped block.
        let arguments_context = BindingContext {
            preserve_boolean_groups: context.preserve_boolean_groups || (context.catalog_types && grouping),
            ..context
        };
        let arguments = if star {
            vec![]
        } else {
            syntax
                .arguments
                .iter()
                .map(|node| {
                    let value = node.variadic_argument().or_else(|| node.named_argument().map(|(_, arg)| arg));
                    OperandInput::read_operand(value.unwrap_or(node), arguments_context, depth + 1)
                })
                .collect::<Option<Vec<_>>>()?
        };
        if plain {
            match syntax.name {
                "greatest" | "least" if context.catalog_types => {
                    return Some(OperandInput::MinMax(syntax.name == "greatest", arguments.into()))
                }
                "coalesce" => return Some(OperandInput::Coalesce(arguments.into(), syntax.arguments)),
                "nullif" => return Some(OperandInput::NullIf(arguments.into())),
                _ => {}
            }
        }
        Some(OperandInput::Call(Box::new(Self {
            schema,
            offset: Some(offset),
            within: syntax.within_group,
            source: syntax.arguments,
            ignore_nulls: syntax.ignore_nulls,
            at_local: syntax.at_local,
            grouping,
            filter_offset: syntax.filter.map_or(0, crate::boolean::offset),
            filter: match syntax.filter {
                Some(test) => Some(Box::new(OperandInput::read_operand(test, context, depth + 1)?)),
                None => None,
            },
            order,
            name: syntax.name,
            arguments,
            star,
            distinct: syntax.quantifier == AggregateQuantifier::Distinct,
            window,
        })))
    }

    pub(super) fn scalar_arguments(&self) -> Option<&[OperandInput<'sql>]> {
        (self.ignore_nulls.is_none() && !self.grouping && self.filter.is_none() && !self.star && !self.distinct && self.window.is_none() && self.order.is_empty()).then_some(&self.arguments)
    }

    pub(super) fn references_column(&self) -> bool {
        self.arguments.iter().chain(self.filter.as_deref()).chain(self.order.iter().map(|key| &key.value)).any(OperandInput::references_column)
            || self
                .window
                .as_ref()
                .is_some_and(WindowSpecInput::references_column)
    }

    /// The FROM shorthand resolves each operand against pg_catalog.unnest
    /// separately, so each column keeps its own element type and collation.
    pub(super) fn bind_unnest_arrays(
        self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        catalog: &dyn BindingCatalog,
    ) -> error::Result<Option<Expr>> {
        let mut arrays = Vec::with_capacity(self.arguments.len());
        let mut fields = Vec::with_capacity(self.arguments.len());
        for (source, argument) in self.source.iter().zip(self.arguments) {
            let call = Self {
                schema: Some("pg_catalog"),
                source: std::slice::from_ref(source),
                offset: self.offset,
                arguments: vec![argument],
                ..Self::keyword(self.name)
            };
            let Some(value) = call.bind(scope, context, ColumnScope::From, catalog)? else {
                return Ok(None);
            };
            let Expr::Call { function: query::Function::Procedure(procedure), operands, return_type, .. } = value else {
                return Err(sql_error::unsupported());
            };
            if procedure.oid != sql_types::postgres::builtins::procedure::UNNEST || operands.len() != 1 {
                return Err(sql_error::unsupported());
            }
            fields.push((self.name.to_owned(), return_type));
            arrays.extend(operands.into_vec());
        }
        let result = sql_types::SqlType::anonymous_record(fields).ok_or_else(sql_error::unsupported)?;
        overload::call(query::Function::UnnestArrays, arrays, result).map(Some)
    }

    pub(super) fn bind(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        location: ColumnScope,
        catalog: &dyn BindingCatalog,
    ) -> error::Result<Option<Expr>> {
        let builtins = catalog.builtins().ok_or_else(sql_error::unsupported)?;
        // HAVING must see the input columns while resolving arguments.
        // Aggregate placement and nesting are checked after overload selection.
        let argument_scope = if location == ColumnScope::Having {
            ColumnScope::HavingAggregate
        } else {
            location
        };
        let prior_aggregates = scope.query.map(|q| q.state.correlated_aggregates.borrow().len());
        let mut arguments = Vec::with_capacity(self.arguments.len());
        for argument in &self.arguments {
            let Some(value) = argument.bind(scope, context, argument_scope, catalog)? else {
                return Ok(None);
            };
            if location == ColumnScope::From {
                crate::srf::Placement::From.check(&value, argument.call_offset())?;
            }
            arguments.push(value);
        }
        let wrong_kind = |message: String| Diagnostic::error(SqlState::WRONG_OBJECT_TYPE, message);
        if self.grouping {
            if !scope.query_aggregates || arguments.is_empty() || arguments.len() > 31
                || arguments.iter().any(|arg| arg.has_aggregate(scope) || arg.has_window(scope)) {
                return Err(crate::diagnostic::grouping());
            }
            let aggregate = Expr::Aggregate(Box::new(query::Aggregate {
                ordered_alias: None,
                function: None, filter: None, arguments, order: Vec::new(), distinct: false,
                nullable: false, return_type: Some(sql_types::Oid::INT4.sql_type()),
                display_width: ColumnWidth::Default,
            }));
            if context.catalog_types {
                if let (Some(frame), Some(start)) = (scope.query, prior_aggregates) {
                    crate::outer_aggregate::register(frame, &aggregate, location, self.offset, start)?;
                }
            }
            return Ok(Some(aggregate));
        }
        // MERGE resolves this expression to the current action in its
        // RETURNING projection. Ordinary expressions have no action row.
        if matches!(self.schema, None | Some("pg_catalog")) && self.name == "merge_action" && arguments.is_empty() {
            let report = Diagnostic::error(SqlState::SYNTAX_ERROR,
                "MERGE_ACTION() can only be used in the RETURNING list of a MERGE command");
            return Err(crate::diagnostic::locate(report.into(), self.offset));
        }
        if let Some((pos, duplicate)) = self.within {
            return self.bind_ordered_set(scope, context, location, catalog, arguments, pos, duplicate);
        }
        // DISTINCT matches ORDER BY against the expressions as written.
        // A function's implicit argument casts are applied only afterwards.
        let written = (self.distinct && !self.order.is_empty()).then(|| arguments.clone());
        let call = overload::bind_function(builtins, self, arguments).map_err(|error| {
            let Some(offset) = self.offset else { return error };
            match error.downcast::<Diagnostic>() {
                Ok(report)
                    if matches!(
                        report.state,
                        SqlState::UNDEFINED_FUNCTION
                            | SqlState::AMBIGUOUS_FUNCTION
                            | SqlState::WRONG_OBJECT_TYPE
                    ) =>
                {
                    report.at_offset(offset).into()
                }
                Ok(report) => report.into(),
                Err(error) => error,
            }
        })?;
        if let BoundCall::Aggregate(_, values, ..) | BoundCall::Window(_, values, ..) = &call {
            let kind = if self.window.is_some() {
                "window"
            } else {
                "aggregate"
            };
            for (index, argument) in values.iter().enumerate() {
                let offset = self
                    .arguments
                    .get(index)
                    .and_then(|input| input.call_offset());
                crate::srf::Placement::Argument(kind).check(argument, offset)?;
            }
        }
        if context.copy_where {
            let forbidden = match &call {
                BoundCall::Scalar(value) if value.returns_set() =>
                    Some((SqlState::FEATURE_NOT_SUPPORTED, "set-returning")),
                BoundCall::Window(..) | BoundCall::Aggregate(..) if self.window.is_some() =>
                    Some((SqlState::WINDOWING_ERROR, "window")),
                BoundCall::Aggregate(..) => Some((SqlState::GROUPING_ERROR, "aggregate")),
                _ => None,
            };
            if let Some((state, kind)) = forbidden {
                let report = Diagnostic::error(state,
                    format!("{kind} functions are not allowed in COPY FROM WHERE conditions"));
                return Err(crate::diagnostic::locate(report.into(), self.offset));
            }
        }
        if self.ignore_nulls.is_some() {
            let error = match &call {
                BoundCall::Scalar(_) => Some(wrong_kind(format!(
                    "RESPECT/IGNORE NULLS specified, but {} is not a window function", self.name))),
                BoundCall::Aggregate(..) => Some(wrong_kind(
                    "aggregate functions do not accept RESPECT/IGNORE NULLS".into())),
                BoundCall::Window(..) => None,
            };
            if let Some(error) = error {
                return Err(crate::diagnostic::locate(error.into(), self.offset));
            }
        }
        let check_nested = |arguments: &[Expr]| -> error::Result<()> {
            if let Some(index) = arguments.iter().position(|value| value.has_window(scope)) {
                let offset = self.arguments.get(index).and_then(OperandInput::call_offset);
                return Err(crate::diagnostic::locate(
                    crate::diagnostic::window("window function calls cannot be nested"), offset));
            }
            Ok(())
        };
        match call {
            BoundCall::Scalar(value) => {
                if self.window.is_some() {
                    let error = wrong_kind(format!(
                        "OVER specified, but {} is not a window function nor an aggregate function", self.name));
                    return Err(crate::diagnostic::locate(error.into(), self.offset));
                }
                if self.scalar_arguments().is_none() {
                    return Err(wrong_kind(format!(
                        "{} is not an aggregate or window function",
                        self.name
                    ))
                    .into());
                }
                Ok(Some(value))
            }
            BoundCall::Aggregate(function, mut arguments, result_type, nullable) => {
                if builtins.ordered_aggregate_kernel(function.oid)?.is_some() {
                    return Err(crate::diagnostic::locate(Diagnostic::error(SqlState::WRONG_OBJECT_TYPE,
                        format!("WITHIN GROUP is required for ordered-set aggregate {}", self.name)).into(), self.offset));
                }
                if arguments.is_empty() && !self.star {
                    let error = wrong_kind(format!(
                        "{}(*) must be used to call a parameterless aggregate function", self.name));
                    return Err(crate::diagnostic::locate(error.into(), self.offset));
                }
                if let Some(window) = &self.window {
                    if self.distinct || !self.order.is_empty() {
                        return Err(sql_error::unsupported());
                    }
                    check_nested(&arguments)?;
                    if let Some(test) = self.filter.as_deref() {
                        let Some(test) = test.bind(scope, context, argument_scope, catalog)? else { return Ok(None) };
                        if test.has_window(scope) {
                            return Err(crate::diagnostic::window("window functions are not allowed in FILTER"));
                        }
                        if test.has_aggregate(scope) {
                            return Err(crate::diagnostic::grouping());
                        }
                        let condition = crate::boolean::coerce(builtins, test, "FILTER", self.filter_offset)?;
                        if sql_types::postgres::builtins::procedure::signature(function.oid).is_none() {
                            // A non-strict transition must distinguish an excluded row from NULL.
                            return window.bind_call(function, true, None, arguments, result_type, nullable, Some(Box::new(condition)), false,
                                self.offset, scope, context, location, catalog);
                        }
                        // COUNT and SUM skip NULL inputs. Guard the argument so
                        // excluded rows never evaluate its expression.
                        use sql_types::postgres::builtins::procedure::*;
                        let value = match (function.oid, arguments.len()) {
                            (COUNT_STAR, 0) => Expr::Boolean(true),
                            (COUNT_ANY | SUM_INT2 | SUM_INT4 | SUM_INT8 | SUM_NUMERIC | SUM_MONEY | SUM_INTERVAL | SUM_FLOAT4 | SUM_FLOAT8, 1) => arguments.pop().unwrap(),
                            _ => return Err(sql_error::unsupported()),
                        };
                        let return_type = value.sql_type().or_else(|| value.try_return_type().cloned());
                        arguments.push(Expr::Case(Box::new(query::CaseExpr {
                            operand: None, comparisons: vec![], arms: vec![[condition, value]],
                            otherwise: Expr::Null, nullable: true, return_type,
                            display_width: catalog_types::ColumnWidth::Default,
                        })));
                    }
                    // Resolve the arguments and frame for privilege checks
                    // before planning decides which windows can execute.
                    return window.bind_call(function, true, None, arguments, result_type, nullable, None, false,
                        self.offset, scope, context, location, catalog);
                }
                let mut order = Vec::with_capacity(self.order.len());
                for key in &self.order {
                    let Some(value) = key.value.bind(scope, context, argument_scope, catalog)? else {
                        return Ok(None);
                    };
                    let key = key.bound(value);
                    use sql_types::query::SortComparison;
                    let ty = key.expression.sql_type();
                    match key.comparison {
                        SortComparison::TextPattern if !ty.as_ref().is_some_and(|t|
                            matches!(t.oid(), sql_types::Oid::TEXT | sql_types::Oid::VARCHAR)) =>
                            return Err(sql_error::unsupported()),
                        SortComparison::RecordImage if !ty.as_ref().is_some_and(|t|
                            t.record_fields().is_some_and(|fields| fields.iter().all(|(_, field)| {
                                use sql_types::Oid;
                                matches!(field.oid(), Oid::FLOAT4 | Oid::FLOAT8 | Oid::INT2 | Oid::INT4 |
                                    Oid::INT8 | Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR)
                            }))) => return Err(sql_error::unsupported()),
                        _ => {}
                    }
                    order.push(key);
                }
                if context.catalog_types {
                    if let Some(i) = arguments.iter().position(|v| v.has_aggregate(scope)) {
                        let pos = self.arguments.get(i).and_then(OperandInput::call_offset);
                        return Err(crate::diagnostic::locate(Diagnostic::error(SqlState::GROUPING_ERROR,
                            "aggregate function calls cannot be nested").into(), pos));
                    }
                }
                let parent_having = context.catalog_types && location == ColumnScope::Where
                    && scope.query.and_then(|q| q.parent).is_some_and(|p|
                        !p.lateral && p.location == ColumnScope::Having)
                    && arguments.iter().any(Expr::references_outer)
                    && arguments.iter().chain(order.iter().map(|key| &key.expression))
                        .all(|e| !e.references_local_input() && !e.references_beyond(1));
                if context.catalog_types && location == ColumnScope::Where && !parent_having {
                    return Err(crate::diagnostic::locate(Diagnostic::error(SqlState::GROUPING_ERROR,
                        "aggregate functions are not allowed in WHERE").into(), self.offset));
                }
                if !scope.query_aggregates
                    || !(parent_having || matches!(
                        location,
                        ColumnScope::FieldList | ColumnScope::Having | ColumnScope::Order
                            | ColumnScope::Limit | ColumnScope::Offset
                    ))
                    || arguments
                        .iter()
                        .chain(order.iter().map(|key| &key.expression))
                        .any(|value| value.has_aggregate(scope) || value.has_window(scope))
                {
                    return Err(crate::diagnostic::grouping());
                }
                // A local input fixes the aggregate at this query level.
                // Correlated fields in its arguments are ordinary outer slots.
                // An aggregate over outer fields alone belongs to a parent.
                let inputs = || arguments.iter().chain(order.iter().map(|key| &key.expression));
                let local = inputs().any(|value| scope.target(value).references_local_input());
                let scalar_parent = matches!(location, ColumnScope::FieldList)
                    && scope.query.and_then(|q| q.parent).is_some_and(|p|
                        !p.lateral && matches!(p.location, ColumnScope::FieldList));
                // Leave references to the immediate lateral parent for
                // register() to classify once FILTER has also been bound.
                let lateral_parent = context.catalog_types
                    && scope.query.and_then(|q| q.parent).is_some_and(|p| p.lateral)
                    && inputs().all(|e| !e.references_beyond(1));
                fn unsupported_input(expr: &Expr, local: bool) -> bool {
                    match expr {
                        Expr::OuterColumn { .. } => !local,
                        Expr::OuterOutput { .. } => true,
                        _ => expr.any_child(|child| unsupported_input(child, local)),
                    }
                }
                if inputs().any(|value| matches!(value, Expr::Row(_)) || unsupported_input(scope.target(value), local || scalar_parent || parent_having || lateral_parent)) {
                    return Ok(None);
                }
                if self.distinct {
                    if let Some(written) = &written {
                        for (key, source) in order.iter_mut().zip(&self.order) {
                            let Some(input) = written.iter().position(|expr| expr == &key.expression)
                                .and_then(|index| arguments.get(index)) else {
                                return Err(Diagnostic::error(SqlState::INVALID_COLUMN_REFERENCE,
                                    "in an aggregate with DISTINCT, ORDER BY expressions must appear in argument list")
                                    .at_offset(source.offset).into());
                            };
                            key.expression = input.clone();
                        }
                    }
                    if arguments.iter().any(|value| value.sql_type().is_some_and(|ty| ty.oid() == sql_types::Oid::JSON)) {
                        return Err(sql_error::Diagnostic::error(sql_error::SqlState::UNDEFINED_FUNCTION,
                            "could not identify an equality operator for type json").into());
                    }
                }
                let filter = if let Some(test) = &self.filter {
                    let Some(test) = test.bind(scope, context, argument_scope, catalog)? else { return Ok(None) };
                    if test.has_window(scope) {
                        return Err(crate::diagnostic::window("window functions are not allowed in FILTER"));
                    }
                    if test.has_aggregate(scope) {
                        let message = if test.references_local_input() || !test.references_outer() {
                            "aggregate functions are not allowed in FILTER"
                        } else {
                            "aggregate function calls cannot be nested"
                        };
                        return Err(Diagnostic::error(SqlState::GROUPING_ERROR, message)
                            .at_offset(self.filter_offset).into());
                    }
                    Some(crate::boolean::coerce(builtins, test, "FILTER", self.filter_offset)?)
                } else { None };
                let aggregate = Expr::Aggregate(Box::new(query::Aggregate {
                    ordered_alias: None,
                    function: Some(function), filter, nullable,
                    arguments,
                    distinct: self.distinct,
                    order,
                    return_type: Some(result_type),
                    display_width: ColumnWidth::Default,
                }));
                if context.catalog_types {
                    if let (Some(frame), Some(start)) = (scope.query, prior_aggregates) {
                        crate::outer_aggregate::register(frame, &aggregate, location, self.offset, start)?;
                    }
                }
                Ok(Some(aggregate))
            }
            BoundCall::Window(function, arguments, alias) => {
                let Some(window) = &self.window else {
                    let error = wrong_kind(format!(
                        "window function {} requires an OVER clause",
                        self.name
                    ));
                    return Err(crate::diagnostic::locate(error.into(), self.offset));
                };
                if self.filter.is_some() || self.distinct || !self.order.is_empty() {
                    return Err(sql_error::unsupported());
                }
                check_nested(&arguments)?;
                use sql_types::postgres::builtins::procedure as proc;
                if self.ignore_nulls.is_some() && !matches!(function.oid,
                    proc::FIRST_VALUE | proc::LAST_VALUE | proc::NTH_VALUE |
                    proc::LEAD | proc::LEAD_OFFSET | proc::LEAD_DEFAULT |
                    proc::LAG | proc::LAG_OFFSET | proc::LAG_DEFAULT)
                {
                    return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                        format!("function {} does not allow RESPECT/IGNORE NULLS", self.name)).into());
                }
                let result = if matches!(function.result, sql_types::Oid::ANYELEMENT | sql_types::Oid::ANYCOMPATIBLE) {
                    arguments.first().and_then(Expr::sql_type).ok_or_else(sql_error::unsupported)?
                } else { function.result.sql_type() };
                let nullable = overload::nullable(function, &arguments);
                window.bind_call(function.into(), false, alias, arguments, result, nullable, None, self.ignore_nulls.unwrap_or(false),
                    self.offset, scope, context, location, catalog)
            }
        }
    }
}
