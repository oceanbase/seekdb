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
use query::{Comparison, ComparisonOperator};

use crate::scalar::OperandInput;
use crate::set::{is_null_output, merge_types, numeric_accuracy, promote_small_integer};
use crate::{BindingCatalog, BindingContext, ColumnScope, Expr, Namespace};
use ::sql_types::SqlType;
use catalog_types::ColumnWidth;

pub use query::CaseExpr;

pub(crate) trait BindCase: Sized {
    fn bind_parts<T>(
        operand: Option<T>,
        arms: impl ExactSizeIterator<Item = (T, T)>,
        otherwise: Option<T>,
        bind: impl FnMut(T) -> error::Result<Option<Expr>>,
    ) -> error::Result<Option<Self>>;
}

impl BindCase for CaseExpr {
    fn bind_parts<T>(
        operand: Option<T>,
        arms: impl ExactSizeIterator<Item = (T, T)>,
        otherwise: Option<T>,
        mut bind: impl FnMut(T) -> error::Result<Option<Expr>>,
    ) -> error::Result<Option<Self>> {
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
            Expr::Null
        };
        Ok(Some(Self {
            operand,
            comparisons: Vec::new(),
            arms: bound_arms,
            otherwise,
            return_type: None,
            nullable: true,
            display_width: catalog_types::ColumnWidth::Default,
        }))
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
        let read = |node| OperandInput::read_operand(node, context, depth + 1);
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
            None => OperandInput::Constant(Expr::Null),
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

    pub(crate) fn bind(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        location: ColumnScope,
        catalog: &impl BindingCatalog,
    ) -> error::Result<Option<Expr>> {
        let bind = |input: &OperandInput<'sql>| {
            input
                .bind(scope, context, location, catalog)
                .map(|value| value.filter(|expr| expr.value_width() == 1))
        };
        let Some(mut bound) = CaseExpr::bind_parts(
            self.operand.as_ref(),
            self.arms
                .iter()
                .map(|[condition, value]| (condition, value)),
            Some(&self.otherwise),
            bind,
        )?
        else {
            return Ok(None);
        };
        if let Some(operand) = &mut bound.operand {
            if let Some(builtins) = catalog.builtins() {
                bound.comparisons = bind_selector(builtins, operand, &mut bound.arms)?;
            } else {
                for [condition, _] in &mut bound.arms {
                    if crate::type_rules::bind_comparison(operand, condition).is_none() {
                        return Ok(None);
                    }
                    bound.comparisons.push(ComparisonOperator::Native(Comparison::Eq).into());
                }
            }
        }
        if let Some(builtins) = catalog.builtins() {
            let values = std::iter::once(&mut bound.otherwise)
                .chain(bound.arms.iter_mut().map(|arm| &mut arm[1]));
            let result = crate::overload::common(builtins, values, "CASE")?;
            bound.return_type = Some(result.sql_type);
            bound.nullable = result.nullable;
            return Ok(Some(Expr::Case(Box::new(bound))));
        }
        let values = bound.arms.iter().map(|arm| &arm[1])
            .chain(std::iter::once(&bound.otherwise));
        let Some(result) = result_type(values) else {
            return Ok(None);
        };
        if let Some((declaration, width, nullable)) = result {
            bound.nullable = nullable;
            bound.display_width = width;
            bound.return_type = Some(declaration);
        } else if matches!(bound.otherwise, Expr::Null)
            && bound
                .arms
                .iter()
                .all(|[_, value]| matches!(value, Expr::Null))
        {
            bound.return_type = Some(SqlType::NULL);
        }
        Ok(Some(Expr::Case(Box::new(bound))))
    }
}

/// The selector has one evaluation slot. Each WHEN resolves its own
/// equality operator and any input conversion against that same value.
fn bind_selector(
    catalog: &dyn crate::catalog::Builtins,
    operand: &mut Expr,
    arms: &mut [[Expr; 2]],
) -> error::Result<Vec<query::SubjectComparison>> {
    // PostgreSQL fixes an unknown selector to text before resolving any
    // WHEN, including an unsupplied prepared parameter.
    if matches!(operand, Expr::Literal(literal) if literal.form == crate::LiteralForm::Text)
        || matches!(operand, Expr::Null | Expr::Parameter(query::BoundParameter::Prepare { sql_type: None, .. }))
    {
        *operand = crate::overload::coerce(
            catalog,
            std::mem::replace(operand, Expr::Null),
            &::sql_types::Oid::TEXT.sql_type(),
            ::sql_types::postgres::routines::Coercion::Explicit,
        )?;
    }
    arms.iter_mut().map(|[condition, _]| {
        crate::overload::subject_comparison(catalog, Comparison::Eq, operand, condition)
    }).collect()
}

pub(crate) fn result_type<'a>(
    values: impl Iterator<Item = &'a Expr> + Clone,
) -> Option<Option<(SqlType, ColumnWidth, bool)>> {
    let mut merged: Option<(SqlType, ColumnWidth)> = None;
    let mut nullable = false;
    let mut integral = 0;
    let mut fractional = 0;
    let collation = crate::type_rules::common_text_collation(values.clone());
    for value in values {
        if is_null_output(value) {
            nullable = true;
            continue;
        }
        let mut arm_type = value.operand_type()?.clone();
        if let Some(collation) = collation {
            if arm_type.is_varchar() && arm_type.collation() != Some(collation) {
                arm_type = SqlType::varchar(arm_type.max_chars()?, collation);
            }
        }
        let exact = arm_type.is_integer() || arm_type.is_decimal();
        if (!exact && !(arm_type.is_varchar() || arm_type.is_varbinary()))
            || merged
                .as_ref()
                .is_some_and(|(previous, _)| previous.is_numeric() != exact)
        {
            return None;
        }
        nullable |= value.nullable();
        if exact {
            let (digits, scale) = numeric_accuracy(&arm_type, value.width());
            if digits < 0 || scale < 0 {
                return None;
            }
            integral = integral.max(digits);
            fractional = fractional.max(scale);
        }
        merged = if merged.is_some() {
            merge_types(merged, Some((arm_type, value.width())))?
        } else {
            Some((arm_type, value.width()))
        };
    }
    let Some((mut declaration, mut width)) = merged else {
        return Some(None);
    };
    if declaration.is_numeric() {
        promote_small_integer(&mut declaration);
        let precision = integral.checked_add(fractional)?.min(65);
        declaration = crate::types::number(declaration, precision, fractional.min(30))?;
        width = ColumnWidth::declared(precision, precision.into());
    }
    Some(Some((declaration, width, nullable)))
}
