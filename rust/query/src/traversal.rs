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

//! Direct expression edges. Keep read-only and mutable walks in lockstep.
//! A subquery is an index into its owning query block, never an inline child.

use crate::{Expr, Predicate};

macro_rules! child_visitors {
    ($method:ident, $walk:ident, $iter:ident $(, $mutable:tt)?) => {
        impl Expr {
            /// Visit each direct child in syntax order, stopping on the first error.
            pub fn $method<E>(
                & $($mutable)? self,
                mut visit: impl FnMut(& $($mutable)? Expr) -> Result<(), E>,
            ) -> Result<(), E> {
                self.$walk(&mut visit)
            }

            // Share the full match across visitors with the same error type.
            fn $walk<E>(
                & $($mutable)? self,
                visit: &mut dyn FnMut(& $($mutable)? Expr) -> Result<(), E>,
            ) -> Result<(), E> {
                match self {
                    Self::DefaultColumn(value)
                    | Self::ConvertCharset { value, .. }
                    | Self::Collate { value, .. }
                    | Self::Quantified { query: value, .. }
                    | Self::MatchAgainst { search: value, .. } => visit(value),
                    Self::Call { operands, .. } | Self::Coalesce { operands, .. } => {
                        operands.$iter().try_for_each(visit)
                    }
                    Self::Row(items) => items.$iter().try_for_each(visit),
                    Self::Predicate(predicate) => predicate.$walk(visit),
                    Self::Case(case) => {
                        case.operand.$iter().try_for_each(&mut *visit)?;
                        case.arms.$iter().flatten().try_for_each(&mut *visit)?;
                        visit(& $($mutable)? case.otherwise)
                    }
                    Self::Aggregate(aggregate) => {
                        aggregate.arguments.$iter().try_for_each(&mut *visit)?;
                        aggregate.filter.$iter().try_for_each(&mut *visit)?;
                        for key in aggregate.order.$iter() {
                            visit(& $($mutable)? key.expression)?;
                        }
                        Ok(())
                    }
                    Self::Window(window) => {
                        window.filter.$iter().try_for_each(|test| visit(test))?;
                        window.arguments.$iter().try_for_each(&mut *visit)?;
                        window.specification.partition.$iter().try_for_each(&mut *visit)?;
                        for key in window.specification.order.$iter() {
                            visit(& $($mutable)? key.expression)?;
                        }
                        for offset in window.frame_offsets.$iter().flatten() {
                            visit(& $($mutable)? offset.value)?;
                        }
                        Ok(())
                    }
                    Self::ElasticMatch { columns, search, options } => {
                        for (_, boost) in columns.$iter() {
                            visit(boost)?;
                        }
                        visit(search)?;
                        visit(options)
                    }
                    Self::Null
                    | Self::StatementTimestamp { .. }
                    | Self::Literal(_)
                    | Self::UserVariable(_)
                    | Self::Boolean(_)
                    | Self::Parameter(_)
                    | Self::Column(_)
                    | Self::InsertedValue(_)
                    | Self::InsertSelectColumn { .. }
                    | Self::OuterColumn { .. }
                    | Self::OuterOutput { .. }
                    | Self::Subquery { .. }
                    | Self::SignedInteger { .. }
                    | Self::UnsignedInteger { .. }
                    | Self::MatchScore
                    | Self::OutputRef { .. } => Ok(()),
                }
            }
        }

        impl Predicate {
            pub fn $method<E>(
                & $($mutable)? self,
                mut visit: impl FnMut(& $($mutable)? Expr) -> Result<(), E>,
            ) -> Result<(), E> {
                self.$walk(&mut visit)
            }

            // Share the full match across visitors with the same error type.
            fn $walk<E>(
                & $($mutable)? self,
                visit: &mut dyn FnMut(& $($mutable)? Expr) -> Result<(), E>,
            ) -> Result<(), E> {
                match self {
                    Self::NullTest { operand, .. }
                    | Self::AutoIncrementNullTest { operand, .. }
                    | Self::Not(operand)
                    | Self::Truth(operand)
                    | Self::Exists { query: operand, .. } => visit(operand),
                    Self::Compare { left, right, .. } => {
                        visit(left)?;
                        visit(right)
                    }
                    Self::Like { operands, .. } => operands.$iter().try_for_each(visit),
                    Self::Logical { operands, .. } => operands.$iter().try_for_each(visit),
                    Self::Between { subject, lower, upper, .. } => {
                        visit(subject)?;
                        visit(lower)?;
                        visit(upper)
                    }
                    Self::Membership { subject, values, .. } => {
                        visit(subject)?;
                        values.$iter().try_for_each(visit)
                    }
                }
            }
        }
    };
}

child_visitors!(try_for_each_child, walk_children, iter);
child_visitors!(try_for_each_child_mut, walk_children_mut, iter_mut, mut);

macro_rules! child_helpers {
    ($node:ty) => {
        impl $node {
            pub fn any_child(&self, mut test: impl FnMut(&Expr) -> bool) -> bool {
                self.try_for_each_child(|child| if test(child) { Err(()) } else { Ok(()) })
                    .is_err()
            }

            pub fn for_each_child(&self, mut visit: impl FnMut(&Expr)) {
                let Ok(()) = self.try_for_each_child(|child| {
                    visit(child);
                    Ok::<_, std::convert::Infallible>(())
                });
            }

            pub fn for_each_child_mut(&mut self, mut visit: impl FnMut(&mut Expr)) {
                let Ok(()) = self.try_for_each_child_mut(|child| {
                    visit(child);
                    Ok::<_, std::convert::Infallible>(())
                });
            }
        }
    };
}

child_helpers!(Expr);
child_helpers!(Predicate);

impl Expr {
    /// An immutable wrapper cannot make a nested call safe to reuse. This
    /// check covers volatility only, not errors or short-circuit evaluation.
    pub fn is_immutable(&self) -> bool {
        use ::sql_types::postgres::{routines::Volatility, Oid};
        let immutable = match self {
            // Use the same SQL body and argument substitution as lowering.
            // Non-inlineable calls still require a session to evaluate.
            Self::Call { sql: Some(def), operands, .. } => {
                return def.volatility == Volatility::Immutable
                    && def.inline(operands).is_some_and(|body| body.is_immutable());
            }
            Self::Call { function, operands, return_type, .. } => {
                // An I/O cast also inherits the output procedure's volatility.
                // These STABLE outputs consult the catalog or session settings.
                let stable_output = return_type.is_text()
                    && matches!(function, crate::Function::Cast | crate::Function::AssignmentCast | crate::Function::CatalogCast { .. })
                    && operands.first().and_then(Self::sql_type).is_some_and(|input| {
                        let oid = input.oid();
                        oid.array_element().is_some()
                            || matches!(oid, Oid::REGPROC | Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ | Oid::INTERVAL)
                    });
                function.is_immutable() && !stable_output
            }
            Self::Case(case) => case.comparisons.iter().all(|operator| operator.is_immutable()),
            Self::Aggregate(aggregate) => aggregate.function.is_none_or(|f| f.volatility == Volatility::Immutable),
            Self::Window(window) => window.function.volatility == Volatility::Immutable,
            Self::Predicate(predicate) => return predicate.is_immutable(),
            Self::UserVariable(_) | Self::Subquery { .. } | Self::StatementTimestamp { .. } => false,
            _ => true,
        };
        immutable && !self.any_child(|child| !child.is_immutable())
    }
}

impl Predicate {
    /// Image equality can distinguish members of the same record group.
    /// Only a direct value equality to a stable, same-type constant fixes it.
    pub fn fixes_record_key(&self, key: &Expr) -> bool {
        let Self::Compare {
            operator: crate::ComparisonOperator::Native(crate::Comparison::Eq),
            left, right, ..
        } = self else { return false };
        let Some(ty) = key.sql_type().filter(|t| t.is_composite()) else { return false };
        let value = if left == key { right } else if right == key { left } else { return false };
        value.sql_type().is_some_and(|other| other.oid() == ty.oid())
            && value.is_immutable() && !value.depends_on_row() && !value.uses_parameter()
    }

    pub fn is_immutable(&self) -> bool {
        let immutable = match self {
            Self::Compare { operator, .. } | Self::Membership { operator, .. } => operator.is_immutable(),
            Self::Between { operators, .. } => operators.iter().all(|operator| operator.is_immutable()),
            _ => true,
        };
        immutable && !self.any_child(|child| !child.is_immutable())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Aggregate, BoundFrameOffset, BoundParameter, Frame, SortKey, Window, WindowSpec};
    use ::sql_types::postgres::{builtins::procedure, routines::routine, Oid};
    use ::sql_types::query::{FrameBound, FrameUnit};

    fn parameter(index: usize) -> Expr {
        Expr::Parameter(BoundParameter::Prepare {
            index,
            sql_type: Some(Oid::INT4.sql_type()),
        })
    }

    fn key(index: usize) -> SortKey {
        SortKey {
            comparison: sql_types::query::SortComparison::Default,
            expression: parameter(index),
            descending: false,
            nulls_first: false,
        }
    }

    #[test]
    fn cloned_predicate_preserves_flags_and_independent_operands() {
        let null_test = |operand, negated, row_width| {
            Expr::Predicate(Box::new(Predicate::NullTest { operand, negated, row_width }))
        };
        let original = null_test(Expr::Row(vec![parameter(0)]), true, Some(1));
        let mut copy = original.clone();
        assert!(copy == original);
        assert!(copy != null_test(Expr::Row(vec![parameter(0)]), false, Some(1)));
        assert!(copy != null_test(Expr::Row(vec![parameter(0)]), true, None));
        copy.for_each_child_mut(|operand| *operand = Expr::Null);
        assert!(copy == null_test(Expr::Null, true, Some(1)));
        assert!(original.uses_parameter());
        assert!(copy != original);
    }

    #[test]
    fn replacement_visits_sort_keys_and_both_frame_offsets_once() {
        let offset = |index| {
            Some(Box::new(BoundFrameOffset {
                implicit_cast: false,
                value: parameter(index),
                interval_unit: None,
            }))
        };
        let mut tree = Expr::Row(vec![
            Expr::Aggregate(Box::new(Aggregate {
                ordered_alias: None,
                function: Some(routine(procedure::SUM_INT4).unwrap().into()), filter: None,
                distinct: false,
                arguments: vec![parameter(0)],
                order: vec![key(1)],
                return_type: Some(Oid::INT8.sql_type()),
                nullable: true,
                display_width: catalog_types::ColumnWidth::Default,
            })),
            Expr::Window(Box::new(Window {
                aggregate: false,
                alias: None,
                filter: None,
                function: routine(procedure::ROW_NUMBER).unwrap().into(),
                arguments: vec![],
                return_type: Some(Oid::INT8.sql_type()),
                nullable: false,
                display_width: catalog_types::ColumnWidth::Default,
                specification: WindowSpec {
                    partition: vec![parameter(2)],
                    order: vec![key(3)],
                    sort_text: vec![],
                },
                frame: Frame {
                    exclusion: Default::default(),
                    unit: FrameUnit::Rows,
                    start: FrameBound::Preceding,
                    end: FrameBound::Following,
                },
                frame_offsets: [offset(4), offset(5)],
                frame_written: true,
                reference: None,
                ignore_nulls: false,
            })),
        ]);
        for index in 0..6 {
            assert!(tree.uses_parameter());
            let result = tree.try_for_each_child_mut(|node| {
                node.try_for_each_child_mut(|value| {
                    if let Expr::Parameter(BoundParameter::Prepare { index, .. }) = value {
                        let position = *index;
                        *value = Expr::Null;
                        return Err(position);
                    }
                    Ok(())
                })
            });
            assert_eq!(result, Err(index));
        }
        assert!(!tree.uses_parameter());
    }
}
