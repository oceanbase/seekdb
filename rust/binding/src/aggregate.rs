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

use crate::tail::SortInput;
use crate::scalar::ExpressionScope;

use parser::{AggregateQuantifier, Node, NodeKind};

use crate::scalar::{OperandInput, MAX_EXPRESSION_DEPTH};
use crate::{BindingContext, ColumnScope, Expr, Namespace};
use ::sql_types::{Oid, SqlType};
use catalog_types::ColumnWidth;

pub use query::AggregateFunction;

pub(crate) trait BindAggregate: Sized {
    fn is_statistical(self) -> bool;
    fn check_supported(self, distinct: bool) -> error::Result<()>;
}

impl BindAggregate for AggregateFunction {
    fn is_statistical(self) -> bool {
        matches!(self, Self::Stddev | Self::StddevPop | Self::StddevSamp
            | Self::Variance | Self::VarPop | Self::VarSamp)
    }

    fn check_supported(self, distinct: bool) -> error::Result<()> {
        if distinct && !matches!(self, Self::Count | Self::ArrayAgg | Self::JsonbAgg | Self::Sum | Self::Avg | Self::Min | Self::Max
            | Self::BoolAnd | Self::BoolOr | Self::Every) {
            Err(sql_error::syntax())
        } else if matches!(self, Self::BitAnd | Self::BitOr | Self::BitXor) {
            Err(sql_error::unsupported())
        } else {
            Ok(())
        }
    }
}

pub use query::Aggregate;

pub(crate) struct AggregateInput<'sql> {
    pub(crate) function: AggregateFunction,
    distinct: bool,
    pub(crate) filter: Option<Box<OperandInput<'sql>>>,
    pub(crate) arguments: Vec<OperandInput<'sql>>,
    order: Vec<SortInput<OperandInput<'sql>>>,
}

impl<'sql> AggregateInput<'sql> {
    pub(crate) fn read(node: &'sql Node, context: BindingContext<'_>, depth: usize) -> Option<Self> {
        let (kind, arguments, quantifier) = node.aggregate_call();
        let function = match kind {
            NodeKind::BoolAnd if context.catalog_types => AggregateFunction::BoolAnd,
            NodeKind::BoolOr if context.catalog_types => AggregateFunction::BoolOr,
            NodeKind::Every if context.catalog_types => AggregateFunction::Every,
            NodeKind::Grouping if context.catalog_types => AggregateFunction::Grouping,
            NodeKind::Count => AggregateFunction::Count,
            NodeKind::JsonbObjectAgg if context.catalog_types => AggregateFunction::JsonbObjectAgg,
            NodeKind::JsonbAgg if context.catalog_types => AggregateFunction::JsonbAgg,
            NodeKind::ArrayAgg if context.catalog_types => AggregateFunction::ArrayAgg,
            NodeKind::StringAgg if context.catalog_types => AggregateFunction::StringAgg,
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
            args if function == AggregateFunction::Grouping || args.len() == 1 || (args.len() == 2 && matches!(function, AggregateFunction::StringAgg | AggregateFunction::JsonbObjectAgg)) || (function == AggregateFunction::Count && distinct) => args
                .iter()
                .map(|arg| OperandInput::read_nested(arg, context, false, depth + 1))
                .collect::<Option<Vec<_>>>()?,
            _ => return None,
        };
        let order = node.aggregate_sort_keys().map(|sort| {
            let value = OperandInput::read_nested(sort.expression, context, false, depth + 1)?;
            Some(SortInput::new(value, &sort, context))
        }).collect::<Option<Vec<_>>>()?;
        let filter = match node.aggregate_filter() {
            None => None,
            Some(test) => Some(Box::new(OperandInput::read_nested(test, context, false, depth + 1)?)),
        };
        Some(Self { function, distinct, arguments, order, filter })
    }

    pub(crate) fn references_column(&self) -> bool {
        self.arguments.iter().chain(self.filter.as_deref()).chain(self.order.iter().map(|key| &key.value))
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
        self.function.check_supported(self.distinct)?;
        if self.function == AggregateFunction::Grouping && self.arguments.len() > 31 {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::PROGRAM_LIMIT_EXCEEDED,
                "GROUPING must have fewer than 32 arguments").into());
        }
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
            if matches!(value, Expr::Row(_)) || value.has_aggregate(scope) || value.uses_query_scope(scope, true) {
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
        if self.distinct && arguments.iter().any(|arg|
            arg.try_return_type().is_some_and(|ty| ty.base_type().builtin() == Some(Oid::JSON))) {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::UNDEFINED_FUNCTION,
                "could not identify an equality operator for type json").into());
        }
        let mut filter = None;
        if let Some(test) = self.filter.as_deref() {
            let Some(condition) = bind_operand(test)? else { return Ok(None) };
            let condition = filter_condition(condition, parameters)?;
            if matches!(self.function, AggregateFunction::ArrayAgg | AggregateFunction::JsonbAgg | AggregateFunction::JsonbObjectAgg | AggregateFunction::StringAgg) {
                filter = Some(condition);
            } else {
                filter_null_skipping_input(self.function, &mut arguments, condition)?;
            }
        }
        let mut order = Vec::with_capacity(self.order.len());
        for key in &self.order {
            let Some(expression) = bind_operand(&key.value)? else { return Ok(None) };
            if self.distinct && matches!(self.function, AggregateFunction::ArrayAgg | AggregateFunction::JsonbAgg) && !arguments.contains(&expression) {
                return Err(sql_error::Diagnostic::error(sql_error::SqlState::INVALID_COLUMN_REFERENCE,
                    "in an aggregate with DISTINCT, ORDER BY expressions must appear in argument list").into());
            }
            order.push(key.bound(expression));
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
        if matches!(self.function, AggregateFunction::ArrayAgg | AggregateFunction::JsonbAgg | AggregateFunction::JsonbObjectAgg | AggregateFunction::StringAgg
            | AggregateFunction::BoolAnd | AggregateFunction::BoolOr | AggregateFunction::Every) {
            if let Some(catalog) = parameters.builtins() {
                let name = self.function.name();
                let mut value = crate::overload::function(catalog, name, arguments)?;
                crate::overload::bind_json_rows(scope.tables, catalog, &mut value)?;
                if let Expr::Aggregate(agg) = &mut value {
                    agg.filter = filter;
                    agg.order = order;
                    agg.distinct = self.distinct;
                }
                return Ok(Some(value));
            }
        }
        let result = result_type(self.function, arguments.first(), context);
        let (return_type, width) = result.unzip();
        Ok(Some(Expr::Aggregate(Box::new(Aggregate {
            filter,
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

pub(crate) fn filter_condition(
    condition: Expr,
    parameters: &impl crate::BindingCatalog,
) -> error::Result<Expr> {
    let condition = if matches!(&condition, Expr::Literal(lit) if lit.form == query::LiteralForm::Text)
        || matches!(condition, Expr::Parameter(_) | Expr::Null)
    {
        let catalog = parameters.builtins().ok_or_else(sql_error::unsupported)?;
        crate::overload::coerce(catalog, condition, Oid::BOOL.sql_type(),
            sql_types::postgres::routines::Coercion::Implicit)?
    } else {
        if condition.try_return_type().is_some_and(|ty| ty.base_type().builtin() != Some(Oid::BOOL)) {
            return Err(sql_error::Diagnostic::error(sql_error::SqlState::DATATYPE_MISMATCH,
                "argument of FILTER must be type boolean").into());
        }
        condition
    };
    Ok(condition)
}

pub(crate) fn filter_null_skipping_input(
    function: AggregateFunction,
    arguments: &mut Vec<Expr>,
    condition: Expr,
) -> error::Result<()> {
    // These aggregates ignore NULL inputs. A searched CASE keeps
    // rejected arguments unevaluated, including for COUNT(DISTINCT).
    let value = match arguments.len() {
        0 if function == AggregateFunction::Count => Expr::Boolean(true),
        1 => arguments.pop().unwrap(),
        _ => return Err(sql_error::unsupported()),
    };
    let return_type = value.sql_type().or_else(|| value.try_return_type().cloned());
    arguments.push(Expr::Case(Box::new(query::CaseExpr {
        operand: None, comparison_type: Default::default(),
        arms: vec![[condition, value]], otherwise: Expr::Null,
        nullable: true, return_type, display_width: ColumnWidth::Default,
    })));
    Ok(())
}

pub(crate) fn result_type(
    function: AggregateFunction,
    argument: Option<&Expr>,
    context: BindingContext<'_>,
) -> Option<(SqlType, ColumnWidth)> {
    use AggregateFunction::{Avg, Count, Max, Min, Sum};
    if function == AggregateFunction::Grouping {
        return Some((Oid::INT4.sql_type(), ColumnWidth::Default));
    }
    if function == Count {
        return Some((Oid::INT8.sql_type(), ColumnWidth::declared(20, 20)));
    }
    let argument = argument?;
    if context.catalog_types {
        use ::sql_types::postgres::Oid;
        let source = argument.sql_type()?;
        let result = match function {
            Min | Max => source,
            Sum | Avg => match source.builtin()? {
                Oid::INT2 | Oid::INT4 if function == Sum => Oid::INT8.sql_type(),
                Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::NUMERIC => Oid::NUMERIC.sql_type(),
                Oid::FLOAT4 if function == Sum => Oid::FLOAT4.sql_type(),
                Oid::FLOAT4 | Oid::FLOAT8 => Oid::FLOAT8.sql_type(),
                _ => return None,
            },
            _ => return Some((Oid::FLOAT8.sql_type(), ColumnWidth::Default)),
        };
        return Some((result, ColumnWidth::Default));
    }
    if function.is_statistical() {
        return Some((Oid::FLOAT8.sql_type(), ColumnWidth::Default));
    }
    let declaration = match argument.operand_type() {
        Some(argument_type) => argument_type,
        None if matches!(function, Sum | Avg) && argument.is_null_literal() => {
            return Some((Oid::FLOAT8.sql_type(), ColumnWidth::Default));
        }
        None => return None,
    };
    match function {
        Min | Max => Some((
            declaration.clone(),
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
    input: &SqlType,
    input_precision: i16,
    average: bool,
    div_precision_increment: i16,
) -> Option<(SqlType, ColumnWidth)> {
    let increment = if average { div_precision_increment } else { 0 };
    if input.is_floating() || input.text_collation().is_some() || input.is_binary_string() {
        return Some((Oid::FLOAT8.sql_type(), ColumnWidth::Default));
    }
    let precision = if average {
        input_precision.saturating_add(increment)
    } else {
        let width = input
            .integer_width()
            .map_or(input_precision, crate::types::integer_display_precision);
        input_precision.max(width).saturating_add(22).min(65)
    };
    let scale = input.scale().max(0).saturating_add(increment).min(30);
    Some((
        crate::types::number(Oid::NUMERIC.sql_type(), precision, scale)?,
        ColumnWidth::Length(precision.into()),
    ))
}
