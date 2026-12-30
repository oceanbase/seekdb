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

//! Boolean tuple keys and index predicates share the same local NOT NULL facts.
use super::{Access, ColumnRef, Comparison, Expr, Oid, Predicate, ScalarValue, TupleSearch};
use query::{ComparisonOperator, ComparisonType, LogicalOperator};

/// Only discard true conjuncts. The remaining expression, including its
/// types, comparison operators, collation and NULL behavior, must match.
pub(super) fn simplify(relation: &catalog::Relation, test: &mut Predicate) {
    match test {
        Predicate::NullTest {
            operand: Expr::Column(ColumnRef::Column(var)),
            negated: true,
            row_width: None,
        } if !var.generated
            && var.relation.0 == 0
            && var.catalog_id().is_some_and(|id| {
                relation
                    .codec()
                    .columns()
                    .iter()
                    .any(|c| c.id == id.0 && c.not_null_for_read)
            }) =>
        {
            *test = Predicate::Truth(Expr::Boolean(true))
        }
        Predicate::Logical {
            operator: LogicalOperator::And,
            operands,
        } => {
            operands.retain_mut(|operand| {
                let Expr::Predicate(term) = operand else {
                    return true;
                };
                simplify(relation, term);
                !matches!(term.as_ref(), Predicate::Truth(Expr::Boolean(true)))
            });
            if operands.is_empty() {
                *test = Predicate::Truth(Expr::Boolean(true));
            } else if operands.len() == 1 {
                *test = match operands.pop().unwrap() {
                    Expr::Predicate(term) => *term,
                    expr => Predicate::Truth(expr),
                };
            }
        }
        _ => {}
    }
}

fn bound(test: &Predicate) -> Option<(&Expr, bool)> {
    let (key, value) = match test {
        Predicate::Truth(key) => (key, true),
        Predicate::Not(key) => (key, false),
        Predicate::Compare {
            operator: ComparisonOperator::Native(Comparison::NullSafeEq | Comparison::Eq) | ComparisonOperator::BooleanTest,
            comparison_type: ComparisonType::Value,
            left,
            right: Expr::Boolean(value),
        } => (left, *value),
        _ => return None,
    };
    (key.sql_type()?.builtin() == Some(Oid::BOOL)).then_some((key, value))
}

pub(super) fn probe(
    access: &Access<'_>,
    relation: &catalog::Relation,
    filter: &mut [Predicate],
    prefer_index: bool,
) -> error::Result<Option<(Oid, TupleSearch)>> {
    for (slot, test) in filter.iter_mut().enumerate() {
        let Some((key, value)) = bound(test) else {
            continue;
        };
        let mut normalized = key.clone();
        if let Expr::Predicate(term) = &mut normalized {
            simplify(relation, term);
        }
        if !prefer_index {
            // Estimate the true bucket of a simple integer comparison from
            // the input histogram. A false bucket may also exclude NULLs.
            let Expr::Predicate(term) = &normalized else {
                continue;
            };
            let Some((Expr::Column(ColumnRef::Column(column)), comparison, limit)) =
                optimizer::physical_planner::integer_bound(term)
            else {
                continue;
            };
            let Some(id) = column.catalog_id() else {
                continue;
            };
            if !value || !super::prefer_partial_scan(access, relation.oid(), id, comparison, limit)?
            {
                continue;
            }
        }
        for index in relation.indexes().iter().filter(|i| !i.partial) {
            let target = relation.index_target(index.oid)?;
            let signed = target.encoding == row_store::IndexEncoding::Signed;
            let matches = if index.column == 0 && target.encoding == row_store::IndexEncoding::Tuple {
                let Some(mut stored) = access.resolver()?.single_index_expression(index.oid)?
                else {
                    continue;
                };
                if let Expr::Predicate(term) = &mut stored {
                    simplify(relation, term);
                }
                stored == normalized
            } else {
                matches!(&normalized, Expr::Column(ColumnRef::Column(var))
                    if var.catalog_id() == Some(query::CatalogColumnId(index.column))
                        && (signed || super::default_prefix(target, relation.codec(), index.column)))
            };
            if !matches {
                continue;
            }
            // In WHERE, equality to a non-null Boolean accepts the same
            // rows as the corresponding IS TRUE / IS FALSE test.
            *test = Predicate::Compare {
                operator: ComparisonOperator::Native(Comparison::Eq),
                comparison_type: ComparisonType::Value,
                left: normalized,
                right: Expr::Boolean(value),
            };
            if signed {
                // The ordinary point path below tuple selection uses the
                // compact signed locator rather than a tuple prefix.
                return Ok(None);
            }
            return Ok(Some((
                index.oid,
                TupleSearch {
                    heap: Some(physical_plan::HeapFetch::Condition(slot)),
                    bound: vec![ScalarValue::boolean(value)],
                    comparison: Comparison::Eq,
                    bitmap: false,
                },
            )));
        }
    }
    Ok(None)
}
