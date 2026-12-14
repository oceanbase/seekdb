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

use parser::{
    query::{Limit, NullPlacement, SortDirection, SortKey},
    LiteralKind, NodeKind,
};

use crate::namespace::Namespace;
use crate::{BindError, ColumnScope, BoundExpr, OperandInput, BindingContext};

#[derive(Clone, Copy)]
pub enum OrderParameter {
    Unsupported,
    Prepare,
    Constant,
}

pub use crate::bound::BoundOrder;

pub use crate::bound::BoundLimit;

pub use crate::bound::LimitValue;

pub struct BoundTail {
    pub order: Vec<BoundOrder>,
    pub limit: Option<BoundLimit>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TailScope {
    Select,
    Write,
}

pub(crate) struct TailInput<'sql> {
    order: Vec<SortInput<'sql>>,
    limit: Option<(OperandInput<'sql>, Option<OperandInput<'sql>>)>,
}

struct SortInput<'sql> {
    value: OrderInput<'sql>,
    descending: bool,
    nulls_first: bool,
}

enum OrderInput<'sql> {
    Position(i32),
    Expression(OperandInput<'sql>),
}

pub(crate) enum OutputReference {
    Found(BoundExpr),
    Missing,
    NeedsParameterEquality,
}

impl<'sql> TailInput<'sql> {
    pub(crate) fn read(
        order: impl ExactSizeIterator<Item = SortKey<'sql>>,
        limit: Option<Limit<'sql>>,
        context: BindingContext<'_>,
        scope: TailScope,
    ) -> Option<Self> {
        let sort_context = BindingContext {
            unicode_column_names: context.unicode_column_names || scope == TailScope::Select,
            ..context
        };
        let mut keys = Vec::with_capacity(order.len());
        for sort in order {
            let descending = sort.direction == SortDirection::Descending;
            let nulls_first = sort.nulls == NullPlacement::First
                || (sort.nulls == NullPlacement::Default && !descending);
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
                            OrderInput::Expression(OperandInput::Constant(BoundExpr::Null))
                        }
                    }
                }
                _ => OrderInput::Expression(OperandInput::read(sort.expression, sort_context)?),
            };
            keys.push(SortInput {
                value,
                descending,
                nulls_first,
            });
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
            Some((operand(limit.count)?, offset))
        } else {
            None
        };
        Some(Self { order: keys, limit })
    }

    pub(crate) fn bind<E>(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        parameters: &impl crate::BindingCatalog<Error = E>,
    ) -> Result<Option<BoundTail>, BindError<E>> {
        let output = scope.output.unwrap_or_default();
        let mut order = Vec::with_capacity(self.order.len());
        for key in &self.order {
            let expression = match &key.value {
                OrderInput::Position(pos) => {
                    let index = (*pos as usize).wrapping_sub(1);
                    let Some(column) = output.get(index) else {
                        return Err(BindError::UnknownColumn(
                            pos.to_string().into_bytes(),
                            ColumnScope::Order,
                        ));
                    };
                    { let inferred = column.expression.expression_type();
BoundExpr::OutputColumn {
                        index: crate::OutputOrdinal(index),
                        nullable: inferred.as_ref().is_none_or(|v| v.nullable), width_info: inferred.as_ref().map_or(sql_types::ColumnWidth::Default, |v| v.width()), return_type: inferred.map(|v| v.logical_type),
                    } }
                }
                OrderInput::Expression(operand) => {
                    let preferred = if let OperandInput::Column([name]) = operand {
                        catalog_output_column(scope, name.as_text(), ColumnScope::Order, parameters)?
                    } else {
                        OutputReference::Missing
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
                            expression
                        }
                    }
                }
            };
            order.push(BoundOrder {
                expression,
                descending: key.descending,
                nulls_first: key.nulls_first,
            });
        }
        let limit = if let Some((count, offset)) = &self.limit {
            let value = |input: &OperandInput<'sql>| {
                input
                    .bind(scope, context, ColumnScope::Order, parameters)
                    .map(|bound| {
                        bound.map(|expression| {
                            let cast_signed = expression
                                .expression_type()
                                .is_none_or(|column_type| {
                                    !matches!(column_type.logical_type.integer_id(), Some(id) if id.is_signed_integer())
                                });
                            LimitValue {
                                expression,
                                cast_signed,
                            }
                        })
                    })
            };
            let Some(count) = value(count)? else {
                return Ok(None);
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
            Some(BoundLimit { count, offset })
        } else {
            None
        };
        Ok(Some(BoundTail { order, limit }))
    }
}

pub(crate) fn output_column<E>(
    scope: &Namespace<'_, '_>,
    name: &[u8],
    location: ColumnScope,
) -> Result<OutputReference, BindError<E>> {
    find_output_column(scope, name, location, <[u8]>::eq_ignore_ascii_case)
}

pub(crate) fn catalog_output_column<E>(
    scope: &Namespace<'_, '_>,
    name: &[u8],
    location: ColumnScope,
    catalog: &impl crate::BindingCatalog<Error = E>,
) -> Result<OutputReference, BindError<E>> {
    find_output_column(scope, name, location, |left, right| {
        catalog.identifier_names_equal(left, right)
    })
}

fn find_output_column<E>(
    scope: &Namespace<'_, '_>,
    name: &[u8],
    location: ColumnScope,
    names_equal: impl Fn(&[u8], &[u8]) -> bool,
) -> Result<OutputReference, BindError<E>> {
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
            if matches!(
                (left, right),
                (BoundExpr::Arithmetic(_), BoundExpr::Arithmetic(_))
                    | (BoundExpr::Bitwise { .. }, BoundExpr::Bitwise { .. })
                    | (BoundExpr::Predicate(_), BoundExpr::Predicate(_))
            ) && (left.uses_parameter() || right.uses_parameter())
            {
                return Ok(OutputReference::NeedsParameterEquality);
            }
            return Err(BindError::AmbiguousColumn(
                name.to_vec(),
                location,
            ));
        }
    }
    let found = first.or_else(|| {
        output.iter().enumerate().find(|(_, column)| {
            column.explicit_alias
                && matches!(
                    column.expression,
                    BoundExpr::Column(crate::BoundColumnRef::Column(_))
                )
                && names_equal(&column.source_name, name)
        })
    });
    Ok(match found {
        Some((index, column)) => OutputReference::Found({ let inferred = column.expression.expression_type();
BoundExpr::OutputColumn {
            index: crate::OutputOrdinal(index),
            nullable: inferred.as_ref().is_none_or(|v| v.nullable), width_info: inferred.as_ref().map_or(sql_types::ColumnWidth::Default, |v| v.width()), return_type: inferred.map(|v| v.logical_type),
        } }),
        None => OutputReference::Missing,
    })
}
