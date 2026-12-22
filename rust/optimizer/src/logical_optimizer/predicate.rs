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

use query::Predicate;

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
    fn apply(&self, predicate: &mut Predicate) -> bool;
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
    pub fn run(&self, filters: &mut [Predicate]) -> bool {
        if filters.is_empty() {
            return false;
        }
        let mut changed = false;
        for phase in &self.phases {
            for predicate in &mut *filters {
                for _ in 0..phase.passes {
                    let mut progress = false;
                    for rule in &phase.rules {
                        progress |= rule.apply(predicate);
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

#[cfg(test)]
mod tests {
    use super::*;
    use query::Expr;

    struct Step(Phase, u8, i64, i64);

    impl PredicateRule for Step {
        fn order(&self) -> (Phase, u8) {
            (self.0, self.1)
        }

        fn apply(&self, predicate: &mut Predicate) -> bool {
            let Predicate::Truth(Expr::SignedInteger { value, .. }) = predicate else {
                return false;
            };
            if *value != self.2 {
                return false;
            }
            *value = self.3;
            true
        }
    }

    fn input() -> [Predicate; 1] {
        [Predicate::Truth(Expr::SignedInteger {
            value: 0,
            precision: 1,
            length: 1,
        })]
    }

    #[test]
    fn earlier_rules_retry_before_the_next_phase() {
        let pipeline = Pipeline::new(vec![
            &Step(Phase::Normalize, 0, 2, 3),
            &Step(Phase::Simplify, 2, 0, 1),
            &Step(Phase::Simplify, 1, 1, 4),
            &Step(Phase::Simplify, 0, 1, 2),
        ]);
        let mut filter = input();
        assert!(pipeline.run(&mut filter));
        assert!(matches!(
            filter[0],
            Predicate::Truth(Expr::SignedInteger { value: 3, .. })
        ));
        assert!(!pipeline.run(&mut filter));
    }

    #[test]
    fn retries_stop_at_the_pass_limit() {
        // Tied rules run in registration order, advancing one step per pass.
        let pipeline = Pipeline::new(vec![
            &Step(Phase::Simplify, 0, 4, 5),
            &Step(Phase::Simplify, 0, 3, 4),
            &Step(Phase::Simplify, 0, 2, 3),
            &Step(Phase::Simplify, 0, 1, 2),
            &Step(Phase::Simplify, 0, 0, 1),
        ]);
        let mut filter = input();
        assert!(pipeline.run(&mut filter));
        assert!(matches!(
            filter[0],
            Predicate::Truth(Expr::SignedInteger { value: 4, .. })
        ));
    }
}
