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

//! Decide which filters can run before probing the next relation.
use query::{ColumnRef, Expr, Predicate};

fn prefix_filter(predicate: &Predicate, width: usize) -> bool {
    fn available(expr: &Expr, width: usize) -> bool {
        match expr {
            Expr::Column(ColumnRef::Column(var)) => var.relation.0 < width,
            Expr::Literal(_) | Expr::SignedInteger { .. } | Expr::Parameter(_) => true,
            Expr::Call {
                function: query::Function::Cast | query::Function::AssignmentCast,
                operands,
                ..
            } => operands.iter().all(|v| available(v, width)),
            _ => false,
        }
    }
    matches!(predicate, Predicate::Compare { left, right, .. }
        if available(left, width) && available(right, width))
}

impl crate::Optimizer {
    pub(crate) fn can_push(&self, predicate: &Predicate, width: usize) -> bool {
        prefix_filter(predicate, width) && (self.pushdown)(predicate, width)
    }

    /// Search sees logical IDs. Test a validated column/literal equality in
    /// the same physical position it would have as the first join input.
    pub(crate) fn can_drive(&self, predicate: &Predicate) -> bool {
        let mut candidate = predicate.clone();
        let Predicate::Compare { left: Expr::Column(ColumnRef::Column(key)), .. } = &mut candidate else {
            return false;
        };
        key.relation = query::RelationIndex(0);
        self.can_push(&candidate, 1)
    }
}

impl crate::LogicalPlan<'_> {
    /// Normalize the source before choosing between fixed and reorderable joins.
    /// Apply and correlated inputs keep their original relation numbers.
    pub(crate) fn take_source_filters(&mut self) -> Result<Vec<Predicate>, crate::Unsupported> {
        let mut filters = self.take_filters();
        collect_inner_filters(self, &mut filters)?;
        Ok(filters)
    }

    /// Keep the original evaluation order, innermost first. A single layer
    /// transfers its vector without copying predicates.
    fn take_filters(&mut self) -> Vec<Predicate> {
        let mut result = Vec::new();
        while let Self::Filter { input, predicates } = self {
            predicates.append(&mut result);
            result = std::mem::take(predicates);
            *self = std::mem::replace(input.as_mut(), Self::OneRow);
        }
        result
    }
}

/// A rule may put a local filter directly above a scan. Collect those
/// comparisons before reordering so both search and lowering see the same
/// relation numbers. Never move a condition across a null-extending join.
pub(crate) fn collect_inner_filters(
    source: &mut crate::LogicalPlan<'_>,
    filters: &mut Vec<Predicate>,
) -> Result<(), crate::Unsupported> {
    use crate::LogicalPlan::{Filter, Join, Scan};
    use query::{ComparisonType, JoinKind};

    fn collect(
        node: &mut crate::LogicalPlan<'_>,
        filters: &mut Vec<Predicate>,
    ) -> Result<(), crate::Unsupported> {
        if !matches!(node, Filter { .. }) {
            return Ok(());
        }
        let local = node.take_filters();
        let Scan { relation, .. } = node else {
            return Err(crate::Unsupported);
        };
        for p in &local {
            if !matches!(p, Predicate::Compare {
                comparison_type: ComparisonType::Value,
                left: Expr::Column(ColumnRef::Column(v)),
                right: Expr::SignedInteger {..}, ..
            } if v.relation == *relation && v.column_type.sql_type.is_signed_integer())
            {
                return Err(crate::Unsupported);
            }
        }
        filters.extend(local);
        Ok(())
    }

    let mut node = source;
    while let Join {
        left,
        right,
        kind: JoinKind::Inner,
        ..
    } = node
    {
        collect(right, filters)?;
        node = left;
    }
    collect(node, filters)
}
