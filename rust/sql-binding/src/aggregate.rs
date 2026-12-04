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

use sql_types::{IntegerType::{Signed, Unsigned}, IntegerWidth::Bits64};
use sql_parser::{AggregateQuantifier, Node, NodeKind};
use sql_parser::query::{NullPlacement, SortDirection};

use crate::scalar::{OperandInput, MAX_EXPRESSION_DEPTH};
use crate::types::{ColumnType, ScalarType};
use crate::{
    BindError, BoundOrder, BoundParameter, ColumnScope, Expression, Namespace, ParameterType,
    QueryContext,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AggregateFunction {
    Count,
    ArrayAgg,
    Sum,
    Avg,
    Min,
    Max,
    Stddev,
    StddevPop,
    StddevSamp,
    Variance,
    VarPop,
    VarSamp,
    BitAnd,
    BitOr,
    BitXor,
}

impl AggregateFunction {
    fn is_statistical(self) -> bool {
        matches!(self, Self::Stddev | Self::StddevPop | Self::StddevSamp
            | Self::Variance | Self::VarPop | Self::VarSamp)
    }

    pub(crate) fn check_distinct<E>(self, distinct: bool) -> Result<(), BindError<E>> {
        if distinct && !matches!(self, Self::Count | Self::ArrayAgg | Self::Sum | Self::Avg | Self::Min | Self::Max) {
            Err(BindError::DistinctNotAllowed)
        } else {
            Ok(())
        }
    }
}

#[derive(Clone, PartialEq)]
pub struct Aggregate {
    pub function: AggregateFunction,
    pub distinct: bool,
    pub arguments: Vec<Expression>,
    pub order: Vec<BoundOrder>,
    pub ty: Option<ColumnType>,
}

pub(crate) struct AggregateInput<'sql> {
    pub(crate) function: AggregateFunction,
    distinct: bool,
    pub(crate) arguments: Vec<OperandInput<'sql>>,
    order: Vec<AggregateSortInput<'sql>>,
}

struct AggregateSortInput<'sql> {
    value: OperandInput<'sql>,
    descending: bool,
    nulls_first: bool,
}

impl<'sql> AggregateInput<'sql> {
    pub(crate) fn read(node: &'sql Node, context: QueryContext<'_>, depth: usize) -> Option<Self> {
        let (kind, arguments, quantifier) = node.aggregate_call();
        let function = match kind {
            NodeKind::Count => AggregateFunction::Count,
            NodeKind::ArrayAgg => AggregateFunction::ArrayAgg,
            NodeKind::Sum => AggregateFunction::Sum,
            NodeKind::Avg => AggregateFunction::Avg,
            NodeKind::Min => AggregateFunction::Min,
            NodeKind::Max => AggregateFunction::Max,
            NodeKind::Stddev => AggregateFunction::Stddev,
            NodeKind::StddevPop => AggregateFunction::StddevPop,
            NodeKind::StddevSamp => AggregateFunction::StddevSamp,
            NodeKind::Variance => AggregateFunction::Variance,
            NodeKind::VarPop => AggregateFunction::VarPop,
            NodeKind::VarSamp => AggregateFunction::VarSamp,
            NodeKind::BitAnd => AggregateFunction::BitAnd,
            NodeKind::BitOr => AggregateFunction::BitOr,
            NodeKind::BitXor => AggregateFunction::BitXor,
            _ => return None,
        };
        if depth >= MAX_EXPRESSION_DEPTH {
            return None;
        }
        let distinct = quantifier == AggregateQuantifier::Distinct;
        let arguments = match arguments {
            [star]
                if star.kind() == NodeKind::Star
                    && function == AggregateFunction::Count
                    && !distinct =>
            {
                Vec::new()
            }
            [] => return None,
            args if args.len() == 1 || (function == AggregateFunction::Count && distinct) => args
                .iter()
                .map(|arg| OperandInput::read_nested(arg, context, false, depth + 1))
                .collect::<Option<Vec<_>>>()?,
            _ => return None,
        };
        let order = node.aggregate_sort_keys().map(|sort| {
            let descending = sort.direction == SortDirection::Descending;
            let nulls_first = sort.nulls == NullPlacement::First
                || (sort.nulls == NullPlacement::Default && !descending);
            Some(AggregateSortInput {
                value: OperandInput::read_nested(sort.expression, context, false, depth + 1)?,
                descending,
                nulls_first,
            })
        }).collect::<Option<Vec<_>>>()?;
        Some(Self { function, distinct, arguments, order })
    }

    pub(crate) fn references_column(&self) -> bool {
        self.arguments.iter().chain(self.order.iter().map(|key| &key.value))
            .any(OperandInput::references_column)
    }

    pub(crate) fn bind<E>(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: QueryContext<'_>,
        location: ColumnScope,
        parameters: &impl crate::BindingCatalog<Error = E>,
    ) -> Result<Option<Expression>, BindError<E>> {
        if !scope.query_aggregates {
            return Ok(None);
        }
        self.function.check_distinct(self.distinct)?;
        // HAVING aggregate arguments can refer to any input column.
        let argument_scope = if location == ColumnScope::Having {
            ColumnScope::HavingAggregate
        } else {
            location
        };
        let inputs = Namespace { query_windows: false, ..*scope };
        let bind_operand = |operand: &OperandInput<'sql>| {
            let Some(value) = operand.bind(&inputs, context, argument_scope, parameters)? else {
                return Ok(None);
            };
            if matches!(value, Expression::Row(_)) || value.has_aggregate(scope) || value.uses_query_scope(scope) {
                return Ok(None);
            }
            if value.has_window(scope) {
                return Err(BindError::Window(crate::WindowError::InvalidPlacement));
            }
            Ok(Some(value))
        };
        let mut arguments = Vec::with_capacity(self.arguments.len());
        for argument in &self.arguments {
            let Some(argument) = bind_operand(argument)? else { return Ok(None) };
            arguments.push(argument);
        }
        let mut order = Vec::with_capacity(self.order.len());
        for key in &self.order {
            let Some(expression) = bind_operand(&key.value)? else { return Ok(None) };
            order.push(BoundOrder { expression, descending: key.descending, nulls_first: key.nulls_first });
        }
        if !matches!(
            location,
            ColumnScope::FieldList | ColumnScope::Having | ColumnScope::Order
        ) {
            if scope.query.is_some_and(|frame| frame.parent.is_some()) {
                // A column-free aggregate can belong to an enclosing query.
                return Ok(None);
            }
            return Err(BindError::InvalidAggregate);
        }
        let ty = result_type(self.function, arguments.first(), context);
        Ok(Some(Expression::Aggregate(Box::new(Aggregate {
            function: self.function,
            distinct: self.distinct,
            arguments,
            order,
            ty,
        }))))
    }
}

pub(crate) fn result_type(
    function: AggregateFunction,
    argument: Option<&Expression>,
    context: QueryContext<'_>,
) -> Option<ColumnType> {
    use AggregateFunction::{Avg, Count, Max, Min, Sum};
    let integer = match function {
        Count => Some(Signed(Bits64)),
        AggregateFunction::BitAnd | AggregateFunction::BitOr | AggregateFunction::BitXor => Some(Unsigned(Bits64)),
        _ => None,
    };
    if let Some(integer) = integer {
        return Some(ColumnType {
            scalar: ScalarType::Integer(integer),
            nullable: true,
            precision: 20,
            scale: 0,
            length: 20,
            length_in_characters: false,
            collation: 63,
        });
    }
    let argument = argument?;
    if function == AggregateFunction::ArrayAgg {
        return crate::array::aggregate_type(argument);
    }
    if function.is_statistical() {
        let scalar = match argument.scalar_type().map(|ty| ty.scalar) {
            Some(ScalarType::UnsignedFloat64) => ScalarType::UnsignedFloat64,
            _ => ScalarType::Float64,
        };
        return Some(ColumnType {
            scalar, nullable: true, precision: -1, scale: -1,
            length: -1, length_in_characters: false, collation: 63,
        });
    }
    let mut ty = match argument.scalar_type() {
        Some(ty) => ty,
        None if matches!(function, Sum | Avg)
            && matches!(
                argument,
                Expression::Null
                    | Expression::Parameter(BoundParameter::Value {
                        ty: ParameterType::Null,
                        ..
                    })
            ) =>
        {
            return Some(ColumnType {
                scalar: ScalarType::Float64,
                nullable: true,
                precision: -1,
                scale: if function == Avg {
                    context.div_precision_increment
                } else {
                    0
                },
                length: -1,
                length_in_characters: false,
                collation: 63,
            });
        }
        None => return None,
    };
    ty.nullable = true;
    match function {
        Min | Max => Some(ty.enum_set_labels()),
        Sum | Avg => Some(numeric_result(
            ty,
            function == Avg,
            context.div_precision_increment,
        )),
        _ => unreachable!("fixed aggregate result types returned above"),
    }
}

fn numeric_result(mut ty: ColumnType, average: bool, div_precision_increment: i16) -> ColumnType {
    use ScalarType::*;

    let increment = if average { div_precision_increment } else { 0 };
    let width = match ty.scalar {
        Integer(integer) => crate::types::integer_display_precision(integer),
        Float32 | UnsignedFloat32 | Float64 | UnsignedFloat64 => {
            ty.scalar = Float64;
            if ty.scale >= 0 {
                ty.scale = ty.scale.saturating_add(increment);
                ty.precision = if average {
                    ty.precision.saturating_add(increment)
                } else {
                    f64::DIGITS as i16 + 2 + ty.scale
                };
                if ty.scale > 30 || ty.precision > 255 {
                    ty.scale = -1;
                    ty.precision = -1;
                }
                ty.length = i32::from(ty.precision);
            }
            return ty;
        }
        Character | Varchar | TinyText | Text | MediumText | LongText | Json | HexString => {
            ty.scalar = Float64;
            ty.scale = if ty.scale >= 0 {
                ty.scale.saturating_add(increment)
            } else {
                ty.scale
            };
            ty.length_in_characters = false;
            ty.collation = 63;
            return ty;
        }
        _ => ty.precision,
    };
    let max_precision = if ty.scalar.integer().is_some() {
        65
    } else {
        81
    };
    ty.scalar = Decimal;
    ty.precision = if average {
        ty.precision.saturating_add(increment)
    } else {
        ty.precision
            .max(width)
            .saturating_add(22)
            .min(max_precision)
    };
    ty.scale = ty.scale.max(0).saturating_add(increment).min(30);
    ty.length = i32::from(ty.precision);
    ty
}
