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

//! Simplify restrictions at their binding site, before join reassociation.
//! The same column can be non-null in ON and null-extended in WHERE.
use super::Catalog;
use query::{
    ColumnRef, Comparison, ComparisonOperator, ComparisonType, Expr, Function, LogicalOperator,
    Predicate, Query, RangeTableEntry, Source,
};

pub(super) fn simplify<C: Catalog>(catalog: C, block: &mut Query<'_>) -> Result<(), C::Error> {
    let mut known = std::collections::BTreeMap::new();
    let mut required = |value: &Expr| -> Result<bool, C::Error> {
        let Expr::Column(ColumnRef::Column(column)) = value else {
            return Ok(false);
        };
        let Some(id) = column.catalog_id() else {
            return Ok(false);
        };
        if column.column_type.nullable || column.generated {
            return Ok(false);
        }
        let Some(RangeTableEntry::Table(table)) = block.relations.get(column.relation.0) else {
            return Ok(false);
        };
        if table.returning_image || table.snapshot.is_some() {
            return Ok(false);
        }
        let columns = match known.entry((table.id, table.only)) {
            std::collections::btree_map::Entry::Occupied(e) => e.into_mut(),
            std::collections::btree_map::Entry::Vacant(e) => {
                e.insert(catalog.read_required_attributes(table.id, table.only)?)
            }
        };
        Ok(columns.contains(&id.0))
    };
    for filter in &mut block.filter {
        reduce(filter, &mut required)?;
    }
    block
        .filter
        .retain(|filter| !matches!(filter, Predicate::Truth(Expr::Boolean(true))));
    for (_, input) in &mut block.sources.nodes {
        if let Source::Join { conditions, .. } = input {
            for condition in conditions {
                reduce(condition, &mut required)?;
            }
        }
    }
    Ok(())
}

fn reduce<E>(
    test: &mut Predicate,
    required: &mut impl FnMut(&Expr) -> Result<bool, E>,
) -> Result<(), E> {
    match test {
        Predicate::Logical { operator, operands } if *operator != LogicalOperator::Xor => {
            let identity = *operator == LogicalOperator::And;
            let mut changed = false;
            for value in &mut *operands {
                if let Expr::Predicate(inner) = value {
                    reduce(inner, required)?;
                    if let Predicate::Truth(Expr::Boolean(result)) = inner.as_ref() {
                        *value = Expr::Boolean(*result);
                        changed = true;
                    }
                }
            }
            if !changed {
                return Ok(());
            }
            operands.retain(|value| value != &Expr::Boolean(identity));
            if operands.is_empty() {
                *test = Predicate::Truth(Expr::Boolean(identity));
            } else if operands.len() == 1 {
                *test = match operands.pop().unwrap() {
                    Expr::Predicate(p) => *p,
                    other => Predicate::Truth(other),
                };
            } else if operands.contains(&Expr::Boolean(!identity))
                && operands.iter().all(Expr::is_immutable)
            {
                *test = Predicate::Truth(Expr::Boolean(!identity));
            }
        }
        Predicate::NullTest {
            operand,
            row_width: None,
            negated,
        } if required(operand)? => {
            *test = Predicate::Truth(Expr::Boolean(*negated));
        }
        _ => {
            let (inner, negated) = match &*test {
                Predicate::Not(Expr::Predicate(inner)) => (inner.as_ref(), true),
                _ => (&*test, false),
            };
            let Predicate::Compare {
                operator: ComparisonOperator::Native(Comparison::NullSafeEq),
                comparison_type: ComparisonType::Value,
                left,
                right,
            } = inner
            else {
                return Ok(());
            };
            let (left, right) = if matches!(left, Expr::Column(_)) {
                (left, right)
            } else {
                (right, left)
            };
            let Expr::Column(ColumnRef::Column(column)) = left else {
                return Ok(());
            };
            let ty = &column.column_type.sql_type;
            if !ty.is_signed_integer() && ty.oid() != sql_types::Oid::BOOL {
                return Ok(());
            }
            if matches!(right, Expr::Null)
                || matches!(right, Expr::Call {
                function: Function::Cast, sql: None, return_type, operands, ..
            } if return_type == ty && matches!(operands.as_ref(), [Expr::Null]))
            {
                *test = if required(left)? {
                    Predicate::Truth(Expr::Boolean(negated))
                } else {
                    Predicate::NullTest {
                        operand: left.clone(),
                        negated,
                        row_width: None,
                    }
                };
            } else if required(left)? {
                if let Expr::Boolean(expected) = right {
                    if ty.oid() == sql_types::Oid::BOOL {
                        *test = if *expected != negated {
                            Predicate::Truth(left.clone())
                        } else {
                            Predicate::Not(left.clone())
                        };
                    }
                } else if ty.is_signed_integer()
                    && (matches!(right, Expr::SignedInteger { .. })
                        || (required(right)? && right.sql_type().is_some_and(|t| t == *ty)))
                {
                    *test = Predicate::Compare {
                        operator: ComparisonOperator::Native(if negated {
                            Comparison::Ne
                        } else {
                            Comparison::Eq
                        }),
                        comparison_type: ComparisonType::Value,
                        left: left.clone(),
                        right: right.clone(),
                    };
                }
            }
        }
    }
    Ok(())
}
