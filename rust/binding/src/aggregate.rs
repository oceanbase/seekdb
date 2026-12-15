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

use crate::scalar::ExpressionScope;

use parser::{AggregateQuantifier, Node, NodeKind};
use parser::query::{NullPlacement, SortDirection};

use crate::scalar::{OperandInput, MAX_EXPRESSION_DEPTH};
use catalog_types::ColumnWidth;
use ::types::{LogicalType, LogicalTypeId};
use crate::{SortKey, ColumnScope, Expr, Namespace, BindingContext};

pub use query::AggregateFunction;

pub(crate) trait BindAggregate: Sized {
    fn is_statistical(self) -> bool;
    fn check_distinct(self, distinct: bool) -> error::Result<()>;
}

impl BindAggregate for AggregateFunction {
    fn is_statistical(self) -> bool {
        matches!(self, Self::Stddev | Self::StddevPop | Self::StddevSamp
            | Self::Variance | Self::VarPop | Self::VarSamp)
    }

    fn check_distinct(self, distinct: bool) -> error::Result<()> {
        if distinct && !matches!(self, Self::Count | Self::Sum | Self::Avg | Self::Min | Self::Max) {
            Err(sql_error::syntax())
        } else {
            Ok(())
        }
    }
}

pub use query::Aggregate;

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
    pub(crate) fn read(node: &'sql Node, context: BindingContext<'_>, depth: usize) -> Option<Self> {
        let (kind, arguments, quantifier) = node.aggregate_call();
        let function = match kind {
            NodeKind::Count => AggregateFunction::Count,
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

    pub(crate) fn bind(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        location: ColumnScope,
        parameters: &impl crate::BindingCatalog,
    ) -> error::Result<Option<Expr>> {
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
            if matches!(value, Expr::Row(_)) || value.has_aggregate(scope) || value.uses_query_scope(scope) {
                return Ok(None);
            }
            if value.has_window(scope) {
                return Err(crate::diagnostic::window("window functions are not allowed in aggregate arguments"));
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
            order.push(SortKey { expression, descending: key.descending, nulls_first: key.nulls_first });
        }
        if !matches!(
            location,
            ColumnScope::FieldList | ColumnScope::Having | ColumnScope::Order
        ) {
            if scope.query.is_some_and(|frame| frame.parent.is_some()) {
                // A column-free aggregate can belong to an enclosing query.
                return Ok(None);
            }
            return Err(crate::diagnostic::grouping());
        }
        let result = result_type(self.function, arguments.first(), context);
        let (return_type, width) = result.unzip();
        Ok(Some(Expr::Aggregate(Box::new(Aggregate {
            function: self.function,
            distinct: self.distinct,
            arguments,
            order,
            nullable: true,
            display_width: width.unwrap_or_default(),
            return_type,
        }))))
    }
}

pub(crate) fn result_type(
    function: AggregateFunction,
    argument: Option<&Expr>,
    context: BindingContext<'_>,
) -> Option<(LogicalType, ColumnWidth)> {
    use AggregateFunction::{Avg, Count, Max, Min, Sum};
    let integer = match function {
        Count => Some(::types::LogicalTypeId::I64),
        AggregateFunction::BitAnd | AggregateFunction::BitOr | AggregateFunction::BitXor => {
            Some(::types::LogicalTypeId::U64)
        }
        _ => None,
    };
    if let Some(integer) = integer {
        return Some((
            LogicalType::integer(integer)?,
            ColumnWidth::declared(20, 20),
        ));
    }
    let argument = argument?;
    if context.catalog_types {
        use ::types::postgres::Builtin;
        let source = argument.logical_type()?;
        let result = match function {
            Min | Max => source,
            Sum | Avg => match source.builtin()? {
                Builtin::Int2 | Builtin::Int4 if function == Sum => Builtin::Int8.logical_type(),
                Builtin::Int2 | Builtin::Int4 | Builtin::Int8 | Builtin::Numeric => {
                    Builtin::Numeric.logical_type()
                }
                Builtin::Float4 if function == Sum => Builtin::Float4.logical_type(),
                Builtin::Float4 | Builtin::Float8 => Builtin::Float8.logical_type(),
                _ => return None,
            },
            _ => return Some((LogicalType::F64, ColumnWidth::Default)),
        };
        return Some((result, ColumnWidth::Default));
    }
    if function.is_statistical() {
        let scalar = match argument
            .operand_type()
            .map(|argument_type| argument_type.id())
        {
            Some(LogicalTypeId::UnsignedF64) => LogicalTypeId::UnsignedF64,
            _ => LogicalTypeId::F64,
        };
        return Some((crate::types::number(scalar, -1, -1)?, ColumnWidth::Default));
    }
    let declaration = match argument.operand_type() {
        Some(argument_type) => argument_type,
        None if matches!(function, Sum | Avg) && argument.is_null_literal() => {
            return Some((
                crate::types::number(
                    LogicalTypeId::F64,
                    -1,
                    if function == Avg {
                        context.div_precision_increment
                    } else {
                        0
                    },
                )?,
                ColumnWidth::Default,
            ));
        }
        None => return None,
    };
    match function {
        Min | Max => Some((
            crate::types::label_string(declaration).unwrap_or_else(|| declaration.clone()),
            argument.width(),
        )),
        Sum | Avg => numeric_result(
            declaration,
            argument.precision(),
            function == Avg,
            context.div_precision_increment,
        ),
        _ => unreachable!("fixed aggregate result types returned above"),
    }
}

fn numeric_result(
    input: &LogicalType,
    input_precision: i16,
    average: bool,
    div_precision_increment: i16,
) -> Option<(LogicalType, ColumnWidth)> {
    use LogicalTypeId::*;
    let increment = if average { div_precision_increment } else { 0 };
    if input.is_floating() {
        let scale = input.scale().saturating_add(increment);
        let precision = if average {
            input_precision.saturating_add(increment)
        } else {
            f64::DIGITS as i16 + 2 + scale
        };
        if input.scale() < 0 || scale > 30 || precision > 255 {
            return Some((LogicalType::F64, ColumnWidth::Default));
        }
        return Some((
            crate::types::number(F64, precision, scale)?,
            ColumnWidth::declared(precision, precision.into()),
        ));
    }
    if input.text_collation().is_some() || input.is_binary_string() || input.id() == Json {
        return Some((LogicalType::F64, ColumnWidth::Default));
    }
    let precision = if average {
        input_precision.saturating_add(increment)
    } else {
        let width = input
            .integer_id()
            .map_or(input_precision, crate::types::integer_display_precision);
        input_precision.max(width).saturating_add(22).min(65)
    };
    let scale = input.scale().max(0).saturating_add(increment).min(30);
    Some((
        crate::types::number(Decimal, precision, scale)?,
        ColumnWidth::Length(precision.into()),
    ))
}
