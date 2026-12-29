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

//! Integer constraints shared by statement pruning and predicate placement.

use super::predicate::{column, comparison, join_key, IntegerComparison};
use query::{Comparison, ComparisonType, Expr, Predicate};
use sql_types::Oid;

type Key = (usize, u64);

impl IntegerComparison {
    // Widen before converting open endpoints. Exclusions are not intervals.
    fn interval(&self) -> Option<(i128, i128)> {
        use Comparison::*;
        let v = i128::from(self.value);
        match self.op {
            Eq => Some((v, v)),
            Gt | Ge => Some((v + i128::from(self.op == Gt), i128::MAX)),
            Lt | Le => Some((i128::MIN, v - i128::from(self.op == Lt))),
            Ne | NullSafeEq => None,
        }
    }

    pub(super) fn implies(&self, other: &Self) -> bool {
        if self.column != other.column {
            return false;
        }
        match (self.interval(), other.interval()) {
            (Some((lo, hi)), Some((a, b))) => a <= lo && hi <= b,
            _ => self.op == other.op && self.value == other.value,
        }
    }
}

struct Class<'a> {
    members: Vec<(Key, &'a Expr)>,
    lower: i128,
    upper: i128,
    facts: Vec<(IntegerComparison, &'a Predicate)>,
}

impl<'a> Class<'a> {
    fn index(classes: &mut Vec<Self>, expr: &'a Expr) -> Option<usize> {
        let key = column(expr)?;
        if let Some(i) = classes
            .iter()
            .position(|c| c.members.iter().any(|m| m.0 == key))
        {
            return Some(i);
        }
        // Other types also use signed storage, e.g. dates and OIDs.
        let bits = match expr.sql_type()?.builtin()? {
            Oid::INT2 => 16,
            Oid::INT4 => 32,
            Oid::INT8 => 64,
            _ => return None,
        };
        let magnitude = 1_i128 << (bits - 1);
        classes.push(Self {
            members: vec![(key, expr)],
            lower: -magnitude,
            upper: magnitude - 1,
            facts: Vec::new(),
        });
        Some(classes.len() - 1)
    }

    fn empty(&self) -> bool {
        self.lower > self.upper
            || (self.lower == self.upper
                && self
                    .facts
                    .iter()
                    .any(|(c, _)| c.op == Comparison::Ne && self.lower == i128::from(c.value)))
    }
}

// Merge all equality edges before considering bounds. A bridge between two
// existing classes must propagate constraints in both directions.
fn classes<'a>(tests: impl Iterator<Item = &'a Predicate>) -> Option<Vec<Class<'a>>> {
    use Comparison::*;
    let mut groups = Vec::new();
    let mut facts = Vec::new();
    for (i, test) in tests.enumerate() {
        if i >= 64 {
            return None;
        }
        let Predicate::Compare {
            left,
            right,
            comparison_type: ComparisonType::Value,
            ..
        } = test
        else {
            return None;
        };
        if let Some(cmp) = comparison(test) {
            facts.push((left, cmp, test));
        } else if join_key(test) && left.sql_type() == right.sql_type() {
            let a = Class::index(&mut groups, left)?;
            let b = Class::index(&mut groups, right)?;
            if a != b {
                let other = groups.swap_remove(a.max(b));
                groups[a.min(b)].members.extend(other.members);
            }
        } else {
            return None;
        }
    }
    for (expr, cmp, test) in facts {
        let i = Class::index(&mut groups, expr)?;
        let group = &mut groups[i];
        if let Some((lo, hi)) = cmp.interval() {
            group.lower = group.lower.max(lo);
            group.upper = group.upper.min(hi);
        } else if cmp.op != Ne {
            return None;
        }
        group.facts.push((cmp, test));
    }
    Some(groups)
}

pub(crate) fn incompatible<'a>(tests: impl Iterator<Item = &'a Predicate>) -> bool {
    classes(tests).is_some_and(|groups| groups.iter().any(Class::empty))
}

// Copy only the original bound operator, with a same-type column substituted.
// Keep the join keys for execution and do not amplify ranges already present
// on the target (the cost model treats scan predicates as independent).
pub(super) fn implied<'a>(tests: impl Iterator<Item = &'a Predicate>) -> Vec<Predicate> {
    use Comparison::*;
    let mut result = Vec::new();
    let Some(groups) = classes(tests) else {
        return result;
    };
    for group in groups {
        if group.members.len() < 2 || group.facts.is_empty() || group.empty() {
            continue;
        }
        let fixed = group.facts.iter().find(|(c, _)| c.op == Eq);
        let lower = group.facts.iter().find(|(c, _)| {
            matches!(c.op, Gt | Ge) && c.interval().is_some_and(|(lo, _)| lo == group.lower)
        });
        let upper = group.facts.iter().find(|(c, _)| {
            matches!(c.op, Lt | Le) && c.interval().is_some_and(|(_, hi)| hi == group.upper)
        });
        for (key, target) in group.members {
            let has = |ops: &[Comparison]| {
                group
                    .facts
                    .iter()
                    .any(|(c, _)| c.column == key && ops.contains(&c.op))
            };
            let mut copy = |test: &Predicate| {
                let mut derived = test.clone();
                if let Predicate::Compare { left, .. } = &mut derived {
                    *left = target.clone();
                }
                result.push(derived);
            };
            if let Some((_, test)) = fixed {
                if !has(&[Eq]) {
                    copy(test);
                }
                continue;
            }
            if let Some((_, test)) = lower.filter(|_| !has(&[Gt, Ge])) {
                copy(test);
            }
            if let Some((_, test)) = upper.filter(|_| !has(&[Lt, Le])) {
                copy(test);
            }
        }
    }
    result
}
