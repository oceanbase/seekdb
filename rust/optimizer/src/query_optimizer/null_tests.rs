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
use sql_types::{Oid, postgres::routines::CastMethod};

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
    simplify_conditions(&mut block.filter, &mut required)?;
    block
        .filter
        .retain(|filter| !matches!(filter, Predicate::Truth(Expr::Boolean(true))));
    for (_, input) in &mut block.sources.nodes {
        if let Source::Join { conditions, .. } = input {
            simplify_conditions(conditions, &mut required)?;
        }
    }
    Ok(())
}

fn simplify_conditions<E>(
    conditions: &mut [Predicate],
    required: &mut impl FnMut(&Expr) -> Result<bool, E>,
) -> Result<(), E> {
    // Binding splits top-level ANDs. A new constant false can suppress
    // evaluation of every other conjunct through the startup filter.
    for test in &mut *conditions {
        test.try_for_each_child_mut(|value| simplify_coalesce(value, required))?;
    }
    let can_reject = conditions.len() <= 1 || conditions.iter().all(safe_predicate);
    for test in conditions {
        reduce(test, required, can_reject)?;
    }
    Ok(())
}

fn constant_null(value: &Expr) -> bool {
    matches!(value, Expr::Null)
        || matches!(value, Expr::Call {
            function: Function::Cast, sql: None, operands, return_type, ..
        } if matches!(operands.as_ref(), [Expr::Null]) && !return_type.is_domain())
}

// Binding has already chosen a common type and inserted any conversions.
// Keep the original operand order, including every potentially evaluated call.
fn simplify_coalesce<E>(
    value: &mut Expr,
    required: &mut impl FnMut(&Expr) -> Result<bool, E>,
) -> Result<(), E> {
    let Expr::Coalesce {
        operands,
        return_type,
        ..
    } = value
    else {
        return value.try_for_each_child_mut(|child| simplify_coalesce(child, required));
    };
    // The subquery slots belong to the whole block. A local rewrite
    // cannot discard the only reference to a slot, even in a dead arm.
    let last_probe = operands.iter().rposition(crate::logical_plan::contains_probe);
    let mut retained = 0;
    for index in 0..operands.len() {
        let item = &mut operands[index];
        simplify_coalesce(item, required)?;
        if constant_null(item) {
            continue;
        }
        let last = non_null(item, required)?;
        operands.swap(retained, index);
        retained += 1;
        if last && last_probe.is_none_or(|probe| probe <= index) {
            break;
        }
    }
    // In an all-NULL list keep one typed NULL, never an empty COALESCE.
    if retained <= 1 && operands.first().and_then(Expr::try_return_type) == Some(return_type) {
        *value = std::mem::replace(&mut operands[0], Expr::Null);
    } else if retained > 0 && retained < operands.len() {
        let mut items = std::mem::take(operands).into_vec();
        items.truncate(retained);
        *operands = items.into();
    }
    Ok(())
}

fn simple_scalar(value: &Expr) -> bool {
    matches!(
        value.try_return_type().and_then(|t| t.builtin()),
        Some(Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::BOOL)
    )
}

fn safe_predicate(predicate: &Predicate) -> bool {
    let safe = match predicate {
        Predicate::NullTest {
            row_width: None, ..
        } => true,
        Predicate::Compare {
            operator,
            comparison_type: ComparisonType::Value,
            left,
            right,
        } => {
            operator.is_immutable()
                && crate::access::key_comparison(*operator).is_some()
                && simple_scalar(left)
                && simple_scalar(right)
        }
        Predicate::Not(_) | Predicate::Truth(_) | Predicate::Logical { .. } => true,
        _ => false,
    };
    safe && !predicate.any_child(|child| !safe_to_skip(child))
}

// Immutability alone does not exclude errors (division, conversions or
// mismatched dimensions of a multidimensional ARRAY, for example).
fn safe_to_skip(value: &Expr) -> bool {
    let safe = match value {
        Expr::Column(ColumnRef::Column(column)) => {
            !column.generated && column.catalog_id().is_some()
        }
        Expr::Boolean(_) | Expr::SignedInteger { .. } | Expr::Coalesce { .. } => true,
        Expr::Case(case) => case.operand.is_none() && case.comparisons.is_empty(),
        Expr::Predicate(predicate) => return safe_predicate(predicate),
        Expr::Call {
            function: Function::ArrayConstructor,
            sql: None,
            operands,
            ..
        } => operands.iter().all(|item| {
            item.try_return_type()
                .and_then(|t| t.builtin())
                .is_some_and(|oid| !oid.is_true_array())
        }),
        Expr::Call {
            function: Function::MinMax { .. },
            sql: None,
            ..
        } => simple_scalar(value),
        Expr::Call {
            function: Function::CatalogCast { cast, .. },
            sql: None,
            ..
        } => {
            cast.method == CastMethod::Binary && cast.source == Oid::INT4 && cast.target == Oid::OID
        }
        _ => constant_null(value),
    };
    safe && !value.any_child(|child| !safe_to_skip(child))
}

// A proof permits dropping the entire evaluation. Check every reachable
// argument even when one of them alone guarantees the result is non-null.
fn non_null<E>(
    value: &Expr,
    required: &mut impl FnMut(&Expr) -> Result<bool, E>,
) -> Result<bool, E> {
    Ok(safe_to_skip(value) && proves_non_null(value, required)?)
}

fn proves_non_null<E>(
    value: &Expr,
    required: &mut impl FnMut(&Expr) -> Result<bool, E>,
) -> Result<bool, E> {
    match value {
        Expr::Column(_) => required(value),
        Expr::Boolean(_) | Expr::SignedInteger { .. } => Ok(true),
        Expr::Coalesce { operands, .. }
        | Expr::Call {
            function: Function::MinMax { .. },
            operands,
            ..
        } => {
            for operand in operands {
                if proves_non_null(operand, required)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        Expr::Call {
            function: Function::ArrayConstructor,
            ..
        } => Ok(true),
        Expr::Call {
            function: Function::CatalogCast { .. },
            operands,
            ..
        } => proves_non_null(&operands[0], required),
        Expr::Case(case) => {
            for [_, result] in &case.arms {
                if !proves_non_null(result, required)? {
                    return Ok(false);
                }
            }
            proves_non_null(&case.otherwise, required)
        }
        Expr::Predicate(predicate) => Ok(matches!(
            &**predicate,
            Predicate::NullTest { .. }
                | Predicate::Compare {
                    operator: ComparisonOperator::Native(Comparison::NullSafeEq) | ComparisonOperator::BooleanTest,
                    ..
                }
        )),
        _ => Ok(false),
    }
}

fn reduce<E>(
    test: &mut Predicate,
    required: &mut impl FnMut(&Expr) -> Result<bool, E>,
    can_reject: bool,
) -> Result<(), E> {
    match test {
        Predicate::Logical { operator, operands } if *operator != LogicalOperator::Xor => {
            let identity = *operator == LogicalOperator::And;
            let mut changed = false;
            for value in &mut *operands {
                if let Expr::Predicate(inner) = value {
                    reduce(inner, required, can_reject)?;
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
                && operands.iter().all(safe_to_skip)
            {
                *test = Predicate::Truth(Expr::Boolean(!identity));
            }
        }
        Predicate::NullTest {
            operand,
            row_width: None,
            negated,
        } if (*negated || can_reject) && non_null(operand, required)? => {
            *test = Predicate::Truth(Expr::Boolean(*negated));
        }
        _ => {
            let (inner, negated) = match &*test {
                Predicate::Not(Expr::Predicate(inner)) => (inner.as_ref(), true),
                _ => (&*test, false),
            };
            let Predicate::Compare {
                operator: ComparisonOperator::Native(Comparison::NullSafeEq) | ComparisonOperator::BooleanTest,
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
