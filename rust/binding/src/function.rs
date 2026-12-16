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

use crate::overload::{self, ResolvedCall};
use crate::scalar::{ExpressionScope, OperandInput, MAX_EXPRESSION_DEPTH};
use crate::window::WindowSpecInput;
use crate::{BindingCatalog, BindingContext, ColumnScope, Expr, Namespace};
use catalog_types::ColumnWidth;
use parser::{expression::FunctionSyntax, AggregateQuantifier, NodeKind};
use sql_error::{Diagnostic, SqlState};

pub(crate) struct CallInput<'sql> {
    schema: Option<&'sql str>,
    pub(super) name: &'sql str,
    plain: bool,
    arguments: Vec<OperandInput<'sql>>,
    star: bool,
    distinct: bool,
    window: Option<WindowSpecInput<'sql>>,
}

impl<'sql> CallInput<'sql> {
    pub(super) fn current_schema() -> Self {
        Self {
            schema: None,
            name: "current_schema",
            plain: true,
            arguments: vec![],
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
        let star = matches!(syntax.arguments, [arg] if arg.kind() == NodeKind::Star);
        let arguments = if star {
            vec![]
        } else {
            syntax
                .arguments
                .iter()
                .map(|value| OperandInput::read_nested(value, context, false, depth + 1))
                .collect::<Option<Vec<_>>>()?
        };
        // COALESCE and NULLIF are SQL syntax with special evaluation rules.
        let plain = schema.is_none()
            && !syntax.quoted
            && !star
            && window.is_none()
            && syntax.quantifier == AggregateQuantifier::Default;
        if plain {
            match syntax.name {
                "coalesce" => return Some(OperandInput::Coalesce(arguments.into())),
                "nullif" => return Some(OperandInput::NullIf(syntax.name, arguments.into())),
                _ => {}
            }
        }
        Some(OperandInput::Call(Box::new(Self {
            schema,
            name: syntax.name,
            plain,
            arguments,
            star,
            distinct: syntax.quantifier == AggregateQuantifier::Distinct,
            window,
        })))
    }

    /// Compatibility extensions absent from pg_catalog. Only consider
    /// these for plain calls after catalog lookup finds no candidate.
    pub(super) fn native_extension(&self) -> Option<query::StringEditFunction> {
        match (self.plain, self.name, self.arguments.len()) {
            (true, "charset", 1) => Some(query::StringEditFunction::Charset),
            (true, "collation", 1) => Some(query::StringEditFunction::CollationName),
            _ => None,
        }
    }

    pub(super) fn scalar_arguments(&self) -> Option<&[OperandInput<'sql>]> {
        (!self.star && !self.distinct && self.window.is_none()).then_some(&self.arguments)
    }

    pub(super) fn references_column(&self) -> bool {
        self.arguments.iter().any(OperandInput::references_column)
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
        if !builtins.builtin_namespace(self.schema)? {
            return Err(Diagnostic::error(
                SqlState::UNDEFINED_FUNCTION,
                format!("function {} does not exist", self.name),
            )
            .into());
        }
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
        let wrong_kind = |message: String| Diagnostic::error(SqlState::WRONG_OBJECT_TYPE, message);
        match overload::resolve_call(builtins, self, arguments)? {
            ResolvedCall::NativeExtension(function, arguments) => Ok(
                crate::scalar::bind_string_edit(function, self.name, arguments, context),
            ),
            ResolvedCall::Scalar(value) => {
                if self.distinct || self.window.is_some() {
                    return Err(wrong_kind(format!(
                        "{} is not an aggregate or window function",
                        self.name
                    ))
                    .into());
                }
                Ok(Some(value))
            }
            ResolvedCall::Aggregate(function, arguments) => {
                if arguments.is_empty() && !self.star {
                    return Err(wrong_kind(format!(
                        "{}(*) must be used to call a parameterless aggregate function",
                        self.name
                    ))
                    .into());
                }
                if self.window.is_some() {
                    // Ordinary aggregates as windows require frame-aware execution.
                    return Err(sql_error::unsupported());
                }
                if !scope.query_aggregates
                    || !matches!(
                        location,
                        ColumnScope::FieldList | ColumnScope::Having | ColumnScope::Order
                    )
                    || arguments
                        .iter()
                        .any(|value| value.has_aggregate(scope) || value.has_window(scope))
                {
                    return Err(crate::diagnostic::grouping());
                }
                if arguments
                    .iter()
                    .any(|value| value.uses_query_scope(scope) || matches!(value, Expr::Row(_)))
                {
                    return Ok(None);
                }
                Ok(Some(Expr::Aggregate(Box::new(query::Aggregate {
                    function: query::BoundFunction::Catalog(function.into()),
                    arguments,
                    distinct: self.distinct,
                    order: Vec::new(),
                    return_type: Some(function.result.sql_type()),
                    display_width: ColumnWidth::Default,
                    nullable: true,
                }))))
            }
            ResolvedCall::Window(function, arguments) => {
                let Some(window) = &self.window else {
                    return Err(wrong_kind(format!(
                        "window function {} requires an OVER clause",
                        self.name
                    ))
                    .into());
                };
                if self.distinct {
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
