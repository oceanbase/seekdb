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

//! Assign WHERE predicates to the earliest legal join input.

use crate::access::key_comparison;
use query::{ColumnRef, Comparison, Expr, JoinKind, Predicate};

pub struct JoinPrefix {
    pub width: usize,
    pub kind: JoinKind,
    pub nullable: bool,
}

impl JoinPrefix {
    /// Never move a post-join test across a null-extension boundary.
    pub fn take_filters(
        &self,
        filters: &mut Vec<Predicate>,
        trailing_product: bool,
        restricted_driver: bool,
    ) -> Vec<Predicate> {
        if self.kind == JoinKind::Anti || self.nullable {
            return Vec::new();
        }
        filters
            .extract_if(.., |p| match p {
                Predicate::NullTest {
                    row_width: None,
                    operand: Expr::Column(ColumnRef::Column(v)),
                    negated,
                } if v.relation.0 < self.width => {
                    if *negated {
                        self.kind == JoinKind::Left || restricted_driver
                    } else {
                        trailing_product
                    }
                }
                _ => prefix_filter(p, self.width),
            })
            .collect()
    }

    /// Place a right-only filter after the lateral projection and its LIMIT.
    pub fn take_lateral_filters(
        &self,
        filters: &mut Vec<Predicate>,
        slot: usize,
    ) -> Vec<Predicate> {
        filters
            .extract_if(.., |p| self.lateral_filter(p, slot))
            .collect()
    }

    pub(super) fn lateral_filter(&self, p: &Predicate, slot: usize) -> bool {
        self.kind == JoinKind::Inner
            && !self.nullable
            && p.is_immutable()
            && prefix_filter(p, slot + 1)
            && !prefix_filter(p, slot)
            && !p.any_child(|e| references_prefix(e, slot))
    }
}

fn references_prefix(expr: &query::Expr, end: usize) -> bool {
    matches!(expr, query::Expr::Column(query::ColumnRef::Column(v)) if v.relation.0 < end)
        || expr.any_child(|e| references_prefix(e, end))
}

/// Keep single-input operators together, including all arms of an OR. A view remains an
/// independent source, so its own quals run before any outer restriction.
fn local_operator(predicate: &Predicate, slot: usize) -> bool {
    fn local(expr: &Expr, slot: usize) -> bool {
        match expr {
            Expr::Collate { value, .. } => local(value, slot),
            Expr::Column(ColumnRef::Column(var)) => var.relation.0 == slot,
            Expr::Null | Expr::Literal(_) | Expr::SignedInteger { .. } => true,
            Expr::Call { operands, .. } => operands.iter().all(|e| local(e, slot)),
            _ => false,
        }
    }
    let operator = |expr: &Expr| {
        let Expr::Call { function, .. } = expr else {
            return false;
        };
        let movable = match function {
            query::Function::Sql {
                operator: Some(_), ..
            } => !expr.exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable),
            query::Function::Procedure(proc) if proc.operator.is_some() => {
                proc.volatility == sql_types::postgres::routines::Volatility::Immutable
                    && !expr.is_volatile()
            }
            _ => false,
        };
        movable && expr.depends_on_row() && local(expr, slot)
    };
    match predicate {
        Predicate::Truth(expr) => operator(expr),
        Predicate::Logical {
            operator: query::LogicalOperator::Or,
            operands,
        } => !operands.is_empty() && operands.iter().all(operator),
        _ => false,
    }
}

pub fn selective_outer(filters: &[Predicate], columns: &[u64], key: usize) -> bool {
    let mut selective = false;
    for predicate in filters {
        if matches!(predicate, Predicate::Exists { negated: false, .. }) {
            continue;
        }
        let Predicate::Compare {
            operator,
            left: Expr::Column(ColumnRef::Column(var)),
            right,
            ..
        } = predicate
        else {
            return false;
        };
        let literal = match right {
            Expr::SignedInteger { .. } => true,
            Expr::Call {
                function: query::Function::Cast | query::Function::CatalogCast { .. },
                operands,
                return_type,
                ..
            } if return_type.is_floating() => {
                matches!(operands.as_ref(), [Expr::SignedInteger { .. }])
            }
            _ => false,
        };
        let Some(op) = key_comparison(*operator) else {
            return false;
        };
        if !literal || var.relation.0 != 0 {
            return false;
        }
        if op == Comparison::Eq {
            if var
                .catalog_id()
                .is_none_or(|id| Some(&id.0) == columns.get(key))
            {
                return false;
            }
            selective = true;
        }
    }
    selective
}

pub fn prefix_filter(predicate: &Predicate, width: usize) -> bool {
    fn available(expr: &Expr, width: usize) -> bool {
        match expr {
            Expr::Column(ColumnRef::Column(var)) => var.relation.0 < width,
            Expr::Literal(_) | Expr::SignedInteger { .. } | Expr::Parameter(_) => true,
            Expr::Call {
                function: query::Function::Cast | query::Function::AssignmentCast,
                operands,
                ..
            }
            | Expr::Coalesce { operands, .. } => operands.iter().all(|v| available(v, width)),
            _ => false,
        }
    }
    (width == 1 && local_operator(predicate, 0))
        || matches!(predicate, Predicate::Compare { left, right, .. }
        if available(left, width) && available(right, width))
}

// A disjunction already attached to the driver is local. It cannot be
// reclassified as a residual condition of the completed join.
pub fn driver_filters(filters: &mut Vec<Predicate>, mut local: Vec<Predicate>) -> Vec<Predicate> {
    let disjunctions = local
        .extract_if(.., |p| matches!(p, Predicate::Logical { .. }))
        .collect();
    filters.extend(local);
    disjunctions
}
