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

//! Simplify restrictions after WHERE and ON meet at the same scan.

use super::PlanRule;
use super::predicate::{column, comparison};
use crate::{LogicalOperator, Unsupported};
use query::{Comparison, Predicate};

pub struct SimplifyConjunctions;

#[derive(PartialEq)]
struct Constraint {
    column: (usize, u64),
    // None denotes a scalar IS NOT NULL test.
    test: Option<(Comparison, i64)>,
}

impl Constraint {
    fn parse(predicate: &Predicate) -> Option<Self> {
        if let Predicate::NullTest {
            operand,
            negated: true,
            row_width: None,
        } = predicate
        {
            return Some(Self {
                column: column(operand)?,
                test: None,
            });
        }
        let cmp = comparison(predicate)?;
        (cmp.op != Comparison::NullSafeEq).then_some(Self {
            column: cmp.column,
            test: Some((cmp.op, cmp.value)),
        })
    }

    fn implies(&self, other: &Self) -> bool {
        if self.column != other.column {
            return false;
        }
        match (self.test, other.test) {
            // A strict comparison can only pass on a non-NULL input.
            (Some(_), None) => true,
            // Preserve equalities, including contradictions, for access planning.
            (Some((Comparison::Eq, fixed)), Some((op, value))) if op != Comparison::Eq => {
                op.test(fixed.cmp(&value))
            }
            _ => false,
        }
    }
}

impl PlanRule for SimplifyConjunctions {
    fn rewrite(&self, node: &mut LogicalOperator<'_>) -> Result<(), Unsupported> {
        let LogicalOperator::Filter { predicates, .. } = node else {
            return Ok(());
        };
        // Bound pairwise implication checks and never skip an observable term.
        if !(2..=32).contains(&predicates.len()) {
            return Ok(());
        }
        let Some(facts) = predicates
            .iter()
            .map(Constraint::parse)
            .collect::<Option<Vec<_>>>()
        else {
            return Ok(());
        };
        let mut entries = facts.iter().enumerate();
        predicates.retain(|_| {
            let (i, fact) = entries.next().unwrap();
            !facts[..i].contains(fact) && !facts.iter().any(|other| other.implies(fact))
        });
        Ok(())
    }
}
