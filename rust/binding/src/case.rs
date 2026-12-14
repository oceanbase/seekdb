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

use parser::Node;

use crate::scalar::OperandInput;
use crate::set::{is_null_output, merge_types, numeric_accuracy, promote_small_integer};
use crate::types::{ExpressionType, LogicalTypeId};
use crate::{BindError, BindingCatalog, ColumnScope, BoundExpr, Namespace, BindingContext};

pub use crate::bound::BoundCase;

pub(crate) trait BindCase: Sized {
    fn bind_parts<T, E>(
        operand: Option<T>,
        arms: impl ExactSizeIterator<Item = (T, T)>,
        otherwise: Option<T>,
        bind: impl FnMut(T) -> Result<Option<BoundExpr>, BindError<E>>,
    ) -> Result<Option<Self>, BindError<E>>;
}

impl BindCase for BoundCase {
    fn bind_parts<T, E>(
        operand: Option<T>,
        arms: impl ExactSizeIterator<Item = (T, T)>,
        otherwise: Option<T>,
        mut bind: impl FnMut(T) -> Result<Option<BoundExpr>, BindError<E>>,
    ) -> Result<Option<Self>, BindError<E>> {
        let operand = if let Some(input) = operand {
            let Some(value) = bind(input)? else {
                return Ok(None);
            };
            Some(value)
        } else {
            None
        };
        let mut bound_arms = Vec::with_capacity(arms.len());
        for (condition, value) in arms {
            let Some(condition) = bind(condition)? else {
                return Ok(None);
            };
            let Some(value) = bind(value)? else {
                return Ok(None);
            };
            bound_arms.push([condition, value]);
        }
        let otherwise = if let Some(input) = otherwise {
            let Some(value) = bind(input)? else {
                return Ok(None);
            };
            value
        } else {
            BoundExpr::Null
        };
        Ok(Some(Self { operand, arms: bound_arms, otherwise, return_type: None, nullable: true, width_info: sql_types::ColumnWidth::Default }))
    }
}

pub(crate) struct CaseInput<'sql> {
    operand: Option<OperandInput<'sql>>,
    arms: Vec<[OperandInput<'sql>; 2]>,
    otherwise: OperandInput<'sql>,
}

impl<'sql> CaseInput<'sql> {
    pub(crate) fn read(node: &'sql Node, context: BindingContext<'_>, depth: usize) -> Option<Self> {
        let syntax = node.case_expression()?;
        let read = |node| OperandInput::read_nested(node, context, false, depth + 1);
        let operand = match syntax.operand() {
            Some(operand) => Some(read(operand)?),
            None => None,
        };
        let arms = syntax
            .arms()
            .map(|(condition, value)| Some([read(condition)?, read(value)?]))
            .collect::<Option<Vec<_>>>()?;
        let otherwise = match syntax.otherwise() {
            Some(value) => read(value)?,
            None => OperandInput::Constant(BoundExpr::Null),
        };
        Some(Self {
            operand,
            arms,
            otherwise,
        })
    }

    pub(crate) fn references_column(&self) -> bool {
        self.operands().any(OperandInput::references_column)
    }

    pub(crate) fn operands(&self) -> impl Iterator<Item = &OperandInput<'sql>> {
        self.operand
            .iter()
            .chain(self.arms.iter().flatten())
            .chain(std::iter::once(&self.otherwise))
    }

    pub(crate) fn bind<E>(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        location: ColumnScope,
        catalog: &impl BindingCatalog<Error = E>,
    ) -> Result<Option<BoundExpr>, BindError<E>> {
        let bind = |input: &OperandInput<'sql>| {
            input
                .bind(scope, context, location, catalog)
                .map(|value| value.filter(|expr| expr.value_width() == 1))
        };
        let Some(mut bound) = BoundCase::bind_parts(
            self.operand.as_ref(),
            self.arms.iter().map(|[condition, value]| (condition, value)),
            Some(&self.otherwise),
            bind,
        )? else {
            return Ok(None);
        };
        let values = bound.arms.iter().map(|arm| &arm[1])
            .chain(std::iter::once(&bound.otherwise));
        crate::type_rules::explicit_collation(values.clone())?;
        if let Some(result_column_type) = result_type(values, context.connection_collation) {
            if let Some(output) = result_column_type {
                bound.nullable = output.nullable;
                bound.width_info = output.width();
                bound.return_type = Some(output.logical_type);
            }
        } else {
            return Ok(None);
        }
        Ok(Some(BoundExpr::Case(Box::new(bound))))
    }
}

pub(crate) fn result_type<'a>(
    values: impl Iterator<Item = &'a BoundExpr> + Clone,
    connection_collation: u16,
) -> Option<Option<ExpressionType>> {
    if let Some(label_type) = crate::scalar::conditional_label_type(values.clone(), connection_collation) {
        return Some(Some(label_type));
    }
    let mut merged: Option<ExpressionType> = None;
    let mut nullable = false;
    let mut integral = 0;
    let mut fractional = 0;
    let collation = crate::type_rules::common_text_collation(values.clone());
    for value in values {
        if is_null_output(value) {
            nullable = true;
            continue;
        }
        let mut arm_type = value.expression_type()?;
        if let Some(collation) = collation {
            if arm_type.id() == LogicalTypeId::Varchar
                && crate::scalar::same_utf8mb4_charset(arm_type.collation(), collation.catalog_id())
            {
                arm_type = ExpressionType::string(arm_type.id(), arm_type.length(), collation.catalog_id(), arm_type.nullable)?;
            }
        }
        let exact = arm_type.logical_type.is_integer() || arm_type.id() == LogicalTypeId::Decimal;
        if (!exact && !matches!(arm_type.id(), LogicalTypeId::Varchar | LogicalTypeId::Varbinary))
            || merged.as_ref().is_some_and(|previous| previous.id().is_numeric() != exact)
        {
            return None;
        }
        nullable |= arm_type.nullable;
        if exact {
            let (digits, scale) = numeric_accuracy(&arm_type);
            if digits < 0 || scale < 0 {
                return None;
            }
            integral = integral.max(digits);
            fractional = fractional.max(scale);
        }
        merged = if merged.is_some() {
            merge_types(merged, Some(arm_type))?
        } else {
            Some(arm_type)
        };
    }
    if let Some(merged_type) = &mut merged {
        merged_type.nullable = nullable;
        if merged_type.id().is_numeric() {
            promote_small_integer(merged_type);
            let precision = integral.checked_add(fractional)?.min(65);
            *merged_type = ExpressionType::number(merged_type.id(), precision, fractional.min(30), nullable)?;
        }
    }
    Some(merged)
}
