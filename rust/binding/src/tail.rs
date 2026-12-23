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

use crate::namespace::LookupError;
use parser::{
    query::{NullPlacement, Limit as ParsedLimit, SortDirection, SortKey as ParsedSortKey},
    LiteralKind, NodeKind,
};

use crate::namespace::Namespace;
use crate::{ColumnScope, Expr, OperandInput, BindingContext};

#[derive(Clone, Copy)]
pub enum OrderParameter {
    Unsupported,
    Prepare,
    Constant,
}

pub use query::SortKey;

pub use query::Limit;

pub use query::LimitValue;

pub struct BoundTail {
    pub order: Vec<SortKey>,
    pub limit: Option<Limit>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TailScope {
    Select,
    Write,
}

pub(crate) struct TailInput<'sql> {
    order: Vec<SortInput<OrderInput<'sql>>>,
    limit: Option<LimitInput<'sql>>,
}

struct LimitInput<'sql> {
    count: Option<OperandInput<'sql>>,
    offset: Option<OperandInput<'sql>>,
}

pub(crate) struct SortInput<T> {
    pub(crate) value: T,
    descending: bool,
    nulls_first: bool,
}

impl<T> SortInput<T> {
    /// PostgreSQL sorts NULL above non-NULL values. Explicit placement wins in both dialects.
    pub(crate) fn new(value: T, key: &ParsedSortKey<'_>, context: BindingContext<'_>) -> Self {
        let descending = key.direction == SortDirection::Descending;
        let nulls_first = match key.nulls {
            NullPlacement::First => true,
            NullPlacement::Last => false,
            NullPlacement::Default if context.catalog_types => descending,
            NullPlacement::Default => !descending,
        };
        Self { value, descending, nulls_first }
    }

    pub(crate) fn bound(&self, expression: Expr) -> SortKey {
        SortKey { expression, descending: self.descending, nulls_first: self.nulls_first }
    }
}

enum OrderInput<'sql> {
    RowStar(&'sql [parser::Node]),
    Position(i32),
    Expression(OperandInput<'sql>),
}

pub(crate) enum OutputReference {
    Found(Expr),
    Missing,
    NeedsParameterEquality,
}

impl<'sql> TailInput<'sql> {
    pub(crate) fn read(
        order: impl ExactSizeIterator<Item = ParsedSortKey<'sql>>,
        limit: Option<ParsedLimit<'sql>>,
        context: BindingContext<'_>,
        scope: TailScope,
    ) -> Option<Self> {
        let sort_context = BindingContext {
            unicode_column_names: context.unicode_column_names || scope == TailScope::Select,
            ..context
        };
        let mut keys = Vec::with_capacity(order.len());
        for sort in order {
            // A constructed record is never NULL. Its fields compare
            // lexicographically, with NULL greater than any non-NULL field.
            if context.catalog_types && scope == TailScope::Select {
                if let Some(fields) = sort.expression.row_expression() {
                    for field in fields {
                        let value = match field.wildcard_path() {
                            Some(path) if (1..=2).contains(&path.len()) => OrderInput::RowStar(path),
                            _ => OrderInput::Expression(OperandInput::read(field, sort_context)?),
                        };
                        let mut key = SortInput::new(value, &sort, context);
                        key.nulls_first = key.descending;
                        keys.push(key);
                    }
                    continue;
                }
            }
            let value = match sort.expression.literal() {
                Some(literal) if literal.kind == LiteralKind::Integer => {
                    if scope == TailScope::Write {
                        return None;
                    }
                    OrderInput::Position(literal.integer as i32)
                }
                Some(literal)
                    if literal.kind == LiteralKind::Placeholder
                        && scope == TailScope::Select && !context.view_definition =>
                {
                    match context.order_parameter {
                        OrderParameter::Unsupported => return None,
                        OrderParameter::Prepare => {
                            OrderInput::Expression(OperandInput::read(sort.expression, context)?)
                        }
                        OrderParameter::Constant => {
                            OrderInput::Expression(OperandInput::Constant(Expr::Null))
                        }
                    }
                }
                _ => OrderInput::Expression(OperandInput::read(sort.expression, sort_context)?),
            };
            keys.push(SortInput::new(value, &sort, context));
        }
        let limit = if let Some(limit) = limit {
            if scope == TailScope::Write && limit.offset.is_some() {
                return None;
            }
            let operand = |node: &'sql parser::Node| {
                matches!(
                    node.kind(),
                    NodeKind::Int | NodeKind::Uint | NodeKind::Parameter
                )
                // LIMIT/OFFSET use the host's limit expression context, which permits markers.
                .then(|| OperandInput::read(node, BindingContext { view_definition: false, ..context }))
                .flatten()
            };
            let offset = match limit.offset {
                Some(offset) => Some(operand(offset)?),
                None => None,
            };
            let count = match limit.count {
                Some(count) => Some(operand(count)?),
                None => None,
            };
            Some(LimitInput { count, offset })
        } else {
            None
        };
        Some(Self { order: keys, limit })
    }

    pub(crate) fn bind(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        parameters: &impl crate::BindingCatalog,
    ) -> error::Result<Option<BoundTail>> {
        let output = scope.output.unwrap_or_default();
        let mut order = Vec::with_capacity(self.order.len());
        for key in &self.order {
            let expression = match &key.value {
                OrderInput::RowStar(path) => {
                    let Some(table) = crate::namespace::qualified_table(path, scope, context)? else {
                        return Ok(None);
                    };
                    for column in &table.columns {
                        if column.visibility != crate::ColumnVisibility::Visible {
                            continue;
                        }
                        scope.check_qualifier(table, &column.name)?;
                        let value = Expr::Column(crate::ColumnRef::Column(table.column_ref(column)));
                        let expr = output.iter().enumerate().find(|(_, item)| item.expression == value)
                            .map(|(index, item)| item.reference(crate::OutputOrdinal(index))).unwrap_or(value);
                        order.push(key.bound(expr));
                    }
                    continue;
                }
                OrderInput::Position(pos) => {
                    let index = (*pos as usize).wrapping_sub(1);
                    let Some(column) = output.get(index) else {
                        return Err(LookupError::UnknownColumn(pos.to_string().into_bytes(),
                            ColumnScope::Order, None).into());
                    };
                    column.reference(crate::OutputOrdinal(index))
                }
                OrderInput::Expression(operand) => {
                    let preferred = match operand {
                        OperandInput::Column([name]) => {
                            catalog_output_column(scope, name.as_text(), ColumnScope::Order, parameters)?
                        }
                        OperandInput::PlVariable { path: [name], .. } => {
                            find_output_column(scope, name.as_text(), ColumnScope::Order,
                                |left, right| parameters.identifier_names_equal(left, right), false)?
                        }
                        _ => OutputReference::Missing,
                    };
                    match preferred {
                        OutputReference::Found(expression) => expression,
                        OutputReference::NeedsParameterEquality => return Ok(None),
                        OutputReference::Missing => {
                            let Some(expression) =
                                operand.bind(scope, context, ColumnScope::Order, parameters)?
                            else {
                                return Ok(None);
                            };
                            // A whole ORDER BY expression names the first matching target,
                            // even when evaluating that target has side effects.
                            output
                                .iter()
                                .enumerate()
                                .find(|(_, column)| column.expression == expression)
                                .map(|(index, column)| column.reference(crate::OutputOrdinal(index)))
                                .unwrap_or(expression)
                        }
                    }
                }
            };
            order.push(key.bound(expression));
        }
        let limit = if let Some(LimitInput { count, offset }) = &self.limit {
            let value = |input: &OperandInput<'sql>| {
                input
                    .bind(scope, context, ColumnScope::Order, parameters)
                    .map(|bound| {
                        bound.map(|expression| {
                            let cast_signed = expression
                                .operand_type()
                                .is_none_or(|column_type| !column_type.is_signed_integer());
                            LimitValue {
                                expression,
                                cast_signed,
                            }
                        })
                    })
            };
            let count = match count {
                Some(count) => {
                    let Some(count) = value(count)? else { return Ok(None) };
                    Some(count)
                }
                None => None,
            };
            let offset = match offset {
                Some(offset) => {
                    let Some(offset) = value(offset)? else {
                        return Ok(None);
                    };
                    Some(offset)
                }
                None => None,
            };
            Some(Limit { count, offset })
        } else {
            None
        };
        Ok(Some(BoundTail { order, limit }))
    }
}

pub(crate) fn output_column(
    scope: &Namespace<'_, '_>,
    name: &[u8],
    location: ColumnScope,
) -> error::Result<OutputReference> {
    find_output_column(scope, name, location, <[u8]>::eq_ignore_ascii_case, true)
}

pub(crate) fn catalog_output_column(
    scope: &Namespace<'_, '_>,
    name: &[u8],
    location: ColumnScope,
    catalog: &impl crate::BindingCatalog,
) -> error::Result<OutputReference> {
    find_output_column(scope, name, location, |left, right| {
        catalog.identifier_names_equal(left, right)
    }, true)
}

fn find_output_column(
    scope: &Namespace<'_, '_>,
    name: &[u8],
    location: ColumnScope,
    names_equal: impl Fn(&[u8], &[u8]) -> bool,
    include_source: bool,
) -> error::Result<OutputReference> {
    let Some(output) = scope.output else {
        return Ok(OutputReference::Missing);
    };
    let mut matches = output
        .iter()
        .enumerate()
        .filter(|(_, column)| names_equal(&column.display_name, name));
    let first = matches.next();
    if let Some((_, first)) = first {
        for (_, column) in matches {
            let left = &first.expression;
            let right = &column.expression;
            if left == right {
                continue;
            }
            // Shared expressions with equal bound operands can carry plan cache constraints.
            if matches!((left, right), (Expr::Predicate(_), Expr::Predicate(_)))
                && (left.uses_parameter() || right.uses_parameter())
            {
                return Ok(OutputReference::NeedsParameterEquality);
            }
            return Err(LookupError::AmbiguousColumn(name.to_vec(),
                location).into());
        }
    }
    let found = first.or_else(|| {
        if !include_source { return None; }
        output.iter().enumerate().find(|(_, column)| {
            column.explicit_alias
                && matches!(
                    column.expression,
                    Expr::Column(crate::ColumnRef::Column(_))
                )
                && names_equal(&column.source_name, name)
        })
    });
    Ok(match found {
        Some((index, column)) => {
            OutputReference::Found(column.reference(crate::OutputOrdinal(index)))
        }
        None => OutputReference::Missing,
    })
}
