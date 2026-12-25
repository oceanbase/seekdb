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

//! Resolve ordered-set signatures using separate direct and sorted arguments.
use super::*;
use sql_types::postgres::{
    builtins::procedure::{self as proc, OrderedSet},
    Oid,
};

impl<'sql> CallInput<'sql> {
    pub(super) fn bind_ordered_set(
        &self,
        scope: &Namespace<'_, 'sql>,
        context: BindingContext<'_>,
        location: ColumnScope,
        catalog: &dyn BindingCatalog,
        mut direct: Vec<Expr>,
        pos: usize,
        duplicate: bool,
    ) -> error::Result<Option<Expr>> {
        let builtins = catalog.builtins().ok_or_else(sql_error::unsupported)?;
        let at = |error: Diagnostic| crate::diagnostic::locate(error.into(), self.offset);
        if duplicate || self.distinct {
            let message = if duplicate {
                "cannot use multiple ORDER BY clauses with WITHIN GROUP"
            } else {
                "cannot use DISTINCT with WITHIN GROUP"
            };
            return Err(Diagnostic::error(SqlState::SYNTAX_ERROR, message)
                .at_offset(pos)
                .into());
        }
        if self.window.is_some() {
            return Err(at(Diagnostic::error(
                SqlState::FEATURE_NOT_SUPPORTED,
                format!(
                    "OVER is not supported for ordered-set aggregate {}",
                    self.name
                ),
            )));
        }
        if !scope.query_aggregates
            || !matches!(
                location,
                ColumnScope::FieldList | ColumnScope::Having | ColumnScope::Order
                    | ColumnScope::Limit | ColumnScope::Offset
            )
        {
            return Err(crate::diagnostic::grouping());
        }
        let mut order = Vec::new();
        for key in &self.order {
            let Some(expr) = key.value.bind(scope, context, location, catalog)? else {
                return Ok(None);
            };
            if expr.has_aggregate(scope) || expr.has_window(scope) {
                return Err(Diagnostic::error(
                    SqlState::GROUPING_ERROR,
                    "aggregate function calls cannot be nested",
                )
                .at_offset(key.offset)
                .into());
            }
            order.push(key.bound(expr));
        }
        let position = |i: usize| self.source.get(i).map(|node| node.span().start);
        for (i, arg) in direct.iter().enumerate() {
            if arg.has_aggregate(scope) || arg.has_window(scope) {
                return Err(crate::diagnostic::locate(
                    Diagnostic::error(
                        SqlState::GROUPING_ERROR,
                        "aggregate function calls cannot be nested",
                    )
                    .into(),
                    position(i),
                ));
            }
            if arg.references_local_input()
                && order.iter().any(|k| k.expression.references_outer())
                && !order.iter().any(|k| k.expression.references_local_input())
            {
                return Err(crate::diagnostic::locate(Diagnostic::error(SqlState::GROUPING_ERROR,
                    "outer-level aggregate cannot contain a lower-level variable in its direct arguments").into(), position(i)));
            }
        }
        let routines = builtins.procedure_oids(self.schema, self.name)?;
        let mut candidates = Vec::new();
        for &id in &routines {
            if let Some(kernel) = builtins.ordered_aggregate_kernel(id)? {
                candidates.push((id, kernel));
            }
        }
        let Some(kind) = candidates.iter().find_map(|&(_, id)| proc::ordered_set(id)) else {
            if routines.is_empty() {
                return Err(at(Diagnostic::error(
                    SqlState::UNDEFINED_FUNCTION,
                    format!("function {} does not exist", self.name),
                )));
            }
            return Err(at(Diagnostic::error(
                SqlState::WRONG_OBJECT_TYPE,
                format!(
                    "{} is not an ordered-set aggregate, so it cannot have WITHIN GROUP",
                    self.name
                ),
            )));
        };
        let hypothetical = kind.hypothetical();
        if (hypothetical && order.len() != direct.len())
            || (!hypothetical
                && (order.len() != 1 || direct.len() != usize::from(kind != OrderedSet::Mode)))
        {
            let types = direct
                .iter()
                .chain(order.iter().map(|k| &k.expression))
                .map(|arg| builtins.type_label(arg.sql_type().map_or(Oid::UNKNOWN, |t| t.oid())))
                .collect::<error::Result<Vec<_>>>()?;
            let mut err = Diagnostic::error(
                SqlState::UNDEFINED_FUNCTION,
                format!(
                    "function {}({}) does not exist",
                    self.name,
                    types.join(", ")
                ),
            );
            if hypothetical {
                err.hint = Some(format!("To use the hypothetical-set aggregate {}, the number of hypothetical direct arguments (here {}) must match the number of ordering columns (here {}).",self.name,direct.len(),order.len()));
            }
            return Err(at(err));
        }
        let (oid, result) = if hypothetical {
            for (i, (arg, key)) in direct.iter_mut().zip(&mut order).enumerate() {
                if let (
                    OperandInput::Collate { name: left, .. },
                    OperandInput::Collate {
                        name: right,
                        offset,
                        ..
                    },
                ) = (&self.arguments[i], &self.order[i].value)
                {
                    if crate::type_rules::explicit_collation([&*arg, &key.expression]).is_err() {
                        return Err(Diagnostic::error(
                            SqlState::COLLATION_MISMATCH,
                            format!(
                                "collation mismatch between explicit collations \"{}\" and \"{}\"",
                                String::from_utf8_lossy(left),
                                String::from_utf8_lossy(right)
                            ),
                        )
                        .at_offset(*offset)
                        .into());
                    }
                }
                overload::common_at(
                    builtins,
                    &mut [&mut key.expression, arg],
                    "WITHIN GROUP",
                    |n| {
                        if n == 0 {
                            Some(self.order[i].offset)
                        } else {
                            position(i)
                        }
                    },
                )
                .map_err(|e| crate::diagnostic::locate(e, position(i)))?;
            }
            let oid = candidates
                .iter()
                .map(|&(_, kernel)| kernel)
                .find(|&oid| proc::ordered_set(oid) == Some(kind))
                .ok_or_else(sql_error::unsupported)?;
            (
                oid,
                proc::signature(oid)
                    .ok_or_else(sql_error::unsupported)?
                    .result
                    .sql_type(),
            )
        } else {
            let key = &mut order[0].expression;
            let mut element = key.sql_type().unwrap_or_else(|| Oid::TEXT.sql_type());
            if kind == OrderedSet::Mode {
                (proc::MODE, element)
            } else {
                let fractions = &mut direct[0];
                let multiple = fractions
                    .sql_type()
                    .is_some_and(|t| t.oid().is_true_array());
                let target = if multiple {
                    Oid::FLOAT8_ARRAY
                } else {
                    Oid::FLOAT8
                };
                overload::coerce_common(builtins, fractions, &target.sql_type())
                    .map_err(|e| crate::diagnostic::locate(e, position(0)))?;
                let oid = if kind == OrderedSet::PercentileDisc {
                    if multiple {
                        proc::PERCENTILE_DISC_MULTI
                    } else {
                        proc::PERCENTILE_DISC
                    }
                } else if element.oid() == Oid::INTERVAL {
                    if multiple {
                        proc::PERCENTILE_CONT_INTERVAL_MULTI
                    } else {
                        proc::PERCENTILE_CONT_INTERVAL
                    }
                } else {
                    element = Oid::FLOAT8.sql_type();
                    overload::coerce_common(builtins, key, &element)?;
                    if multiple {
                        proc::PERCENTILE_CONT_FLOAT8_MULTI
                    } else {
                        proc::PERCENTILE_CONT_FLOAT8
                    }
                };
                let result = if multiple {
                    element
                        .oid()
                        .array_type()
                        .ok_or_else(sql_error::unsupported)?
                        .sql_type()
                } else {
                    element
                };
                (oid, result)
            }
        };
        let &(owner, _) = candidates
            .iter()
            .find(|&&(_, kernel)| kernel == oid)
            .ok_or_else(|| {
                at(Diagnostic::error(
                    SqlState::UNDEFINED_FUNCTION,
                    format!("function {} does not exist", self.name),
                ))
            })?;
        builtins.require_execute(owner)?;
        let filter = if let Some(test) = &self.filter {
            let Some(test) = test.bind(scope, context, location, catalog)? else {
                return Ok(None);
            };
            if test.has_aggregate(scope) || test.has_window(scope) {
                return Err(crate::diagnostic::grouping());
            }
            Some(crate::boolean::coerce(
                builtins,
                test,
                "FILTER",
                self.filter_offset,
            )?)
        } else {
            None
        };
        Ok(Some(Expr::Aggregate(Box::new(query::Aggregate {
            ordered_alias: (owner != oid).then_some(owner),
            function: Some(query::ProcedureRef::aggregate(
                oid,
                sql_types::postgres::routines::Volatility::Immutable,
            )),
            arguments: direct,
            order,
            filter,
            distinct: false,
            return_type: Some(result),
            nullable: !hypothetical,
            display_width: ColumnWidth::Default,
        }))))
    }
}
