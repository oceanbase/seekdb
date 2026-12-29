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

//! Schedule local rewrites of bound filter predicates.

use crate::ExpressionEvaluator;
use query::{ColumnRef, Comparison, Expr, Predicate};
use sql_types::Oid;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    Simplify,
    Normalize,
}

pub trait PredicateRule: Sync {
    /// Lower priorities run first within a phase. Ties retain registration order.
    fn order(&self) -> (Phase, u8);

    /// A second application without an intervening rewrite is a no-op.
    fn is_idempotent(&self) -> bool {
        false
    }

    /// Report a change only after a semantics-preserving rewrite.
    fn apply(&self, predicate: &mut Predicate, evaluator: &dyn ExpressionEvaluator) -> bool;
}

pub struct Pipeline {
    phases: Vec<Batch>,
}

struct Batch {
    rules: Box<[&'static dyn PredicateRule]>,
    passes: usize,
}

const MAX_PASSES: usize = 4;

impl Pipeline {
    pub fn new(mut rules: Vec<&'static dyn PredicateRule>) -> Self {
        rules.sort_by_key(|rule| rule.order());
        let phases = rules
            .chunk_by(|a, b| a.order().0 == b.order().0)
            .map(|group| Batch {
                rules: group.into(),
                // Multiple rules can enable each other even if individually idempotent.
                passes: match group {
                    [rule] if rule.is_idempotent() => 1,
                    _ => MAX_PASSES,
                },
            })
            .collect();
        Self { phases }
    }

    /// Registration only rebuilds batches at configuration time.
    pub fn register(&mut self, rule: &'static dyn PredicateRule) {
        let mut rules: Vec<_> = self
            .phases
            .iter()
            .flat_map(|batch| batch.rules.iter().copied())
            .collect();
        rules.push(rule);
        *self = Self::new(rules);
    }

    /// Each predicate is independent. Limit retries even for conflicting rules.
    pub fn run(&self, filters: &mut [Predicate], evaluator: &dyn ExpressionEvaluator) -> bool {
        if filters.is_empty() {
            return false;
        }
        let mut changed = false;
        for phase in &self.phases {
            for predicate in &mut *filters {
                for _ in 0..phase.passes {
                    let mut progress = false;
                    for rule in &phase.rules {
                        progress |= rule.apply(predicate, evaluator);
                    }
                    if !progress {
                        break;
                    }
                    changed = true;
                }
            }
        }
        changed
    }
}

/// Only native comparisons on bound integer columns can change evaluation order.
pub(super) fn column(expr: &Expr) -> Option<(usize, u64)> {
    let Expr::Column(ColumnRef::Column(v)) = expr else {
        return None;
    };
    v.column_type
        .sql_type
        .is_signed_integer()
        .then_some((v.relation.0, v.catalog_id()?.0))
}

pub(super) struct IntegerComparison {
    pub column: (usize, u64),
    pub op: Comparison,
    pub value: i64,
}

pub(super) fn comparison(test: &Predicate) -> Option<IntegerComparison> {
    let Predicate::Compare {
        left,
        right: Expr::SignedInteger { value, .. },
        operator,
        comparison_type: query::ComparisonType::Value,
    } = test
    else {
        return None;
    };
    let op = crate::access::key_comparison(*operator)?;
    if !test.is_immutable() {
        return None;
    }
    Some(IntegerComparison {
        column: column(left)?,
        op,
        value: *value,
    })
}

/// A local scan equality fixes the number of distinct values to at most one.
pub(crate) fn fixed_column(test: &Predicate) -> Option<u64> {
    let cmp = comparison(test)?;
    (cmp.op == Comparison::Eq).then_some(cmp.column.1)
}

pub(super) fn restriction(test: &Predicate) -> Option<usize> {
    Some(comparison(test)?.column.0)
}

pub(crate) fn join_key(test: &Predicate) -> bool {
    matches!(test, Predicate::Compare { left, right, operator, .. }
        if column(left).zip(column(right)).is_some_and(|(a, b)| a.0 != b.0)
            && crate::access::key_comparison(*operator) == Some(query::Comparison::Eq) && test.is_immutable())
}

pub(super) fn integer(e: &Expr) -> bool {
    matches!(e, Expr::Column(ColumnRef::Column(v))
        if matches!(v.column_type.sql_type.builtin(), Some(Oid::INT2 | Oid::INT4 | Oid::INT8)))
}

// Immutability alone does not rule out errors such as division by zero.
pub(super) fn simple_restriction(p: &Predicate) -> bool {
    match p {
        Predicate::Compare {
            left,
            operator,
            right: Expr::SignedInteger { .. },
            comparison_type: query::ComparisonType::Value,
        } => {
            integer(left) && crate::access::key_comparison(*operator).is_some() && p.is_immutable()
        }
        Predicate::NullTest {
            operand,
            row_width: None,
            ..
        } => integer(operand),
        _ => false,
    }
}
