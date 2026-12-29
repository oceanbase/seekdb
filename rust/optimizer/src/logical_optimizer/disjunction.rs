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

//! Expose common scan restrictions without distributing AND over OR.

use super::PlanRule;
use super::predicate::{comparison, join_key, restriction};
use crate::{LogicalOperator, Unsupported};
use query::{Expr, LogicalOperator as BooleanOperator, Predicate};

pub struct FactorDisjunctions;

// Bound intersection work even for machine-generated lists of alternatives.
const MAX_WIDTH: usize = 16;

fn terms(arm: &Expr) -> &[Expr] {
    if let Expr::Predicate(test) = arm {
        if let Predicate::Logical {
            operator: BooleanOperator::And,
            operands,
        } = test.as_ref()
        {
            return operands;
        }
    }
    std::slice::from_ref(arm)
}

fn slot(term: &Expr) -> Option<usize> {
    let Expr::Predicate(test) = term else {
        return None;
    };
    restriction(test)
}

// Validate every arm before changing evaluation order. In particular,
// immutability alone would still admit division by zero.
pub(super) fn safe(test: &Predicate, width: usize) -> bool {
    let Predicate::Logical {
        operator: BooleanOperator::Or,
        operands,
    } = test
    else {
        return restriction(test).is_some_and(|i| i < width) || join_key(test);
    };
    (2..=MAX_WIDTH).contains(&operands.len())
        && operands.iter().map(terms).all(|items| {
            (1..=MAX_WIDTH).contains(&items.len())
                && items.iter().all(|t| slot(t).is_some_and(|i| i < width))
        })
}

impl PlanRule for FactorDisjunctions {
    fn rewrite(&self, node: &mut LogicalOperator<'_>) -> Result<(), Unsupported> {
        let LogicalOperator::Filter { predicates, .. } = node else {
            return Ok(());
        };
        if !predicates
            .iter()
            .any(|p| matches!(p, Predicate::Logical { .. }))
            || !predicates.iter().all(|p| safe(p, usize::MAX))
        {
            return Ok(());
        }
        for mut test in std::mem::take(predicates) {
            if let Predicate::Logical { operands, .. } = &mut test {
                absorb(operands);
                if factor(operands, predicates) {
                    continue;
                }
            }
            predicates.push(test);
        }
        Ok(())
    }
}

// A narrower arm adds no rows to a wider one. Only compare against
// singleton arms, keeping the first of equivalent alternatives. The
// caller has already checked every operand and bounded both dimensions.
fn absorb(arms: &mut Vec<Expr>) {
    let facts = arms
        .iter()
        .map(|arm| {
            terms(arm)
                .iter()
                .filter_map(|expr| match expr {
                    Expr::Predicate(p) => comparison(p),
                    _ => None,
                })
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let mut index = 0;
    arms.retain(|_| {
        let i = index;
        index += 1;
        !facts.iter().enumerate().any(|(j, alternative)| {
            let [wide] = alternative.as_slice() else {
                return false;
            };
            i != j
                && facts[i].iter().any(|term| {
                    term.implies(wide) && (facts[i].len() > 1 || j < i || !wide.implies(term))
                })
        })
    });
}

// (A AND B) OR (A AND C) becomes A AND (B OR C). If one arm is
// exactly A, the common terms alone suffice, including when A is NULL.
fn factor(arms: &mut [Expr], output: &mut Vec<Predicate>) -> bool {
    let start = output.len();
    let shortest = arms
        .iter()
        .map(terms)
        .min_by_key(|items| items.len())
        .unwrap();
    for term in shortest {
        let Expr::Predicate(test) = term else {
            unreachable!()
        };
        if !output[start..].contains(test) && arms.iter().all(|arm| terms(arm).contains(term)) {
            output.push(test.as_ref().clone());
        }
    }
    let common = &output[start..];
    if common.is_empty() {
        return false;
    }
    for arm in arms {
        let Expr::Predicate(test) = arm else {
            unreachable!()
        };
        let Predicate::Logical { operands, .. } = test.as_mut() else {
            return true;
        };
        operands.retain(|term| !matches!(term, Expr::Predicate(p) if common.contains(p)));
        match operands.len() {
            0 => return true,
            1 => *arm = operands.pop().unwrap(),
            _ => {}
        }
    }
    false
}

/// Move a whole single-input OR. For a mixed OR each branch must restrict
/// the target. Keep the original to reject combinations across branches.
pub(super) fn push(test: Predicate, mut emit: impl FnMut(usize, Predicate)) -> Option<Predicate> {
    let Predicate::Logical { operands: arms, .. } = &test else {
        return Some(test);
    };
    // Only inputs mentioned by the first arm can occur in every arm.
    let mut seen = Vec::new();
    for input in terms(&arms[0]).iter().filter_map(slot) {
        if seen.contains(&input) {
            continue;
        }
        seen.push(input);
        let local = |term: &Expr| slot(term) == Some(input);
        if arms.iter().flat_map(terms).all(local) {
            emit(input, test);
            return None;
        }
        if !arms.iter().all(|arm| terms(arm).iter().any(local)) {
            continue;
        }
        let operands = arms
            .iter()
            .map(|arm| {
                let mut items: Vec<_> = terms(arm).iter().filter(|t| local(t)).cloned().collect();
                if items.len() == 1 {
                    items.pop().unwrap()
                } else {
                    Expr::Predicate(Box::new(Predicate::Logical {
                        operator: BooleanOperator::And,
                        operands: items,
                    }))
                }
            })
            .collect();
        emit(
            input,
            Predicate::Logical {
                operator: BooleanOperator::Or,
                operands,
            },
        );
    }
    Some(test)
}
