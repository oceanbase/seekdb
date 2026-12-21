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

pub(crate) struct CallInput<'sql> {
    pub(super) schema: Option<&'sql str>,
    pub(super) source: &'sql [parser::Node],
    pub(super) name: &'sql str,
    arguments: Vec<OperandInput<'sql>>,
    order: Vec<SortInput<OperandInput<'sql>>>,
    filter: Option<OperandInput<'sql>>,
    star: bool,
    distinct: bool,
    window: Option<WindowSpecInput<'sql>>,
}

impl<'sql> CallInput<'sql> {
    pub(super) fn keyword(name: &'sql str) -> Self {
        Self {
            schema: None,
            source: &[],
            name,
            arguments: vec![],
            order: vec![],
            filter: None,
            star: false,
            distinct: false,
            window: None,
        }
    }

    pub(super) fn read(
        syntax: FunctionSyntax<'sql>,
        context: BindingContext<'_>,
        depth: usize,
    ) -> Option<OperandInput<'sql>> {
        if depth >= MAX_EXPRESSION_DEPTH {
            return None;
        }
        let schema = match syntax.qualifiers {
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
        let filter = match syntax.filter {
            Some(node) => Some(OperandInput::read_operand(node, context, depth + 1)?),
            None => None,
        };
        let star = matches!(syntax.arguments, [arg] if arg.kind() == NodeKind::Star);
        let arguments = if star {
            vec![]
        } else {
            syntax
                .arguments
                .iter()
                .map(|value| OperandInput::read_operand(value.call_argument().0, context, depth + 1))
                .collect::<Option<Vec<_>>>()?
        };
        // COALESCE and NULLIF are SQL syntax with special evaluation rules.
        let plain = schema.is_none()
            && !syntax.arguments.iter().any(|arg| arg.kind() == NodeKind::CallArgument)
            && !syntax.quoted
            && !star
            && filter.is_none()
            && window.is_none()
            && order.is_empty()
            && syntax.quantifier == AggregateQuantifier::Default;
        if plain {
            match syntax.name {
                "greatest" | "least" if context.catalog_types => {
                    return Some(OperandInput::MinMax(syntax.name == "greatest", arguments.into()))
                }
                "coalesce" => return Some(OperandInput::Coalesce(arguments.into())),
                "nullif" => return Some(OperandInput::NullIf(arguments.into())),
                _ => {}
            }
        }
        Some(OperandInput::Call(Box::new(Self {
            schema,
            source: syntax.arguments,
            order,
            name: syntax.name,
            arguments,
            filter,
            star,
            distinct: syntax.quantifier == AggregateQuantifier::Distinct,
            window,
        })))
    }

    pub(super) fn scalar_arguments(&self) -> Option<&[OperandInput<'sql>]> {
        (self.filter.is_none() && !self.star && !self.distinct && self.window.is_none() && self.order.is_empty()).then_some(&self.arguments)
    }

    pub(super) fn references_column(&self) -> bool {
        self.arguments.iter().chain(&self.filter).chain(self.order.iter().map(|key| &key.value)).any(OperandInput::references_column)
            || self
                .window
                .as_ref()
                .is_some_and(WindowSpecInput::references_column)
    }

    pub(super) fn bind(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        location: ColumnScope,
        catalog: &impl BindingCatalog,
    ) -> error::Result<Option<Expr>> {
        let builtins = catalog.builtins().ok_or_else(sql_error::unsupported)?;
        // HAVING must see the input columns while resolving arguments.
        // Aggregate placement and nesting are checked after overload selection.
        let argument_scope = if location == ColumnScope::Having {
            ColumnScope::HavingAggregate
        } else {
            location
        };
        let mut arguments = Vec::with_capacity(self.arguments.len());
        for argument in &self.arguments {
            let Some(value) = argument.bind(scope, context, argument_scope, catalog)? else {
                return Ok(None);
            };
            arguments.push(value);
        }
        if self.window.is_some() && arguments.iter().any(Expr::contains_set_returning_call) {
            return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                "window function calls cannot contain set-returning function calls").into());
        }
        let filter = if let Some(filter) = &self.filter {
            let context = BindingContext { srf_restriction: Some("FILTER"), ..context };
            let Some(value) = filter.bind(scope, context, argument_scope, catalog)? else {
                return Ok(None);
            };
            if value.has_aggregate(scope) || value.has_window(scope) {
                return Err(crate::diagnostic::grouping());
            }
            if !matches!(value, Expr::Null) && value.sql_type() != Some(sql_types::Oid::BOOL.sql_type()) {
                return Err(Diagnostic::error(SqlState::DATATYPE_MISMATCH, "argument of FILTER must be type boolean").into());
            }
            Some(value)
        } else {
            None
        };
        let wrong_kind = |message: String| Diagnostic::error(SqlState::WRONG_OBJECT_TYPE, message);
        match overload::bind_function(builtins, self, arguments)? {
            BoundCall::Scalar(value) => {
                if value.returns_set() {
                    if let Some(location) = context.srf_restriction {
                        return Err(crate::diagnostic::set_in(location));
                    }
                }
                if value.returns_set() && scope.query.is_some() {
                    match location {
                        ColumnScope::Where => return Err(crate::diagnostic::set_in("WHERE")),
                        ColumnScope::On => return Err(crate::diagnostic::set_in("JOIN conditions")),
                        ColumnScope::Having => return Err(crate::diagnostic::set_in("HAVING")),
                        _ => {}
                    }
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
            BoundCall::Aggregate(mut function, mut arguments, result_type) => {
                if arguments.iter().any(Expr::contains_set_returning_call) {
                    return Err(Diagnostic::error(SqlState::FEATURE_NOT_SUPPORTED,
                        "aggregate function calls cannot contain set-returning function calls").into());
                }
                if arguments.is_empty() && !self.star {
                    return Err(wrong_kind(format!(
                        "{}(*) must be used to call a parameterless aggregate function",
                        self.name
                    ))
                    .into());
                }
                if let Some(condition) = filter {
                    use sql_types::postgres::{builtins::procedure, routines::routine};
                    // Only null-discarding single-input aggregates can use a
                    // guarded argument without changing transition semantics.
                    if self.window.is_some() || function.oid == procedure::ARRAY_AGG {
                        return Err(sql_error::unsupported());
                    }
                    if function.oid == procedure::COUNT_STAR {
                        function = routine(procedure::COUNT_ANY).ok_or_else(sql_error::unsupported)?;
                        arguments.push(Expr::Boolean(true));
                    }
                    let [argument] = arguments.as_mut_slice() else { return Err(sql_error::unsupported()) };
                    let return_type = argument.sql_type();
                    let value = std::mem::replace(argument, Expr::Null);
                    *argument = Expr::Case(Box::new(query::CaseExpr {
                        operand: None,
                        comparisons: Vec::new(),
                        arms: vec![[condition, value]],
                        otherwise: Expr::Null,
                        return_type,
                        nullable: true,
                        display_width: ColumnWidth::Default,
                    }));
                }
                if let Some(window) = &self.window {
                    if self.distinct || !self.order.is_empty() {
                        return Err(sql_error::unsupported());
                    }
                    if arguments.iter().any(|value| value.has_window(scope)) {
                        return Err(crate::diagnostic::window("window function calls cannot be nested"));
                    }
                    // Resolve the arguments and frame for privilege checks
                    // before planning decides which windows can execute.
                    return window.bind_call(function, arguments, scope, context, location, catalog);
                }
                let mut order = Vec::with_capacity(self.order.len());
                for key in &self.order {
                    let Some(value) = key.value.bind(scope, context, argument_scope, catalog)? else {
                        return Ok(None);
                    };
                    order.push(key.bound(value));
                }
                if !scope.query_aggregates
                    || !matches!(
                        location,
                        ColumnScope::FieldList | ColumnScope::Having | ColumnScope::Order
                    )
                    || arguments
                        .iter()
                        .chain(order.iter().map(|key| &key.expression))
                        .any(|value| value.has_aggregate(scope) || value.has_window(scope))
                {
                    return Err(crate::diagnostic::grouping());
                }
                if arguments
                    .iter()
                    .chain(order.iter().map(|key| &key.expression))
                    .any(|value| value.uses_query_scope(scope) || matches!(value, Expr::Row(_)))
                {
                    return Ok(None);
                }
                Ok(Some(Expr::Aggregate(Box::new(query::Aggregate {
                    function: function.into(),
                    nullable: overload::nullable(function, &arguments),
                    arguments,
                    distinct: self.distinct,
                    order,
                    return_type: Some(result_type),
                    display_width: ColumnWidth::Default,
                }))))
            }
            BoundCall::Window(function, arguments) => {
                if filter.is_some() {
                    return Err(sql_error::unsupported());
                }
                let Some(window) = &self.window else {
                    return Err(wrong_kind(format!(
                        "window function {} requires an OVER clause",
                        self.name
                    ))
                    .into());
                };
                if self.distinct || !self.order.is_empty() {
                    return Err(sql_error::unsupported());
                }
                if arguments.iter().any(|value| value.has_window(scope)) {
                    return Err(crate::diagnostic::window(
                        "window function calls cannot be nested",
                    ));
                }
                window.bind_call(function, arguments, scope, context, location, catalog)
            }
        }
    }
}
