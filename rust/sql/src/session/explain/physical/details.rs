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

//! Fields common to TEXT and JSON. Borrow the selected operator and emit
//! its properties in display order without allocating a second plan tree.
use super::{Action, ActionDetail, Algorithm, Grouping, Operator, SortRun, Step};
use sql_types::postgres::identifier::quote;

pub(super) enum Detail<'a> {
    Text(&'static str, &'a str),
    List(&'static str, &'a [String]),
    Names(&'static str, &'a [String]),
    Flag(&'static str, bool),
    Count(&'static str, u64),
    RemovedCount(&'static str, u64),
    Removed(&'static str, f64),
    Sampling(&'static str, &'a str, Option<&'a str>),
    Cache(&'a executor::CacheStats),
    Rescan(&'static str, u64),
    Sort(&'a SortRun),
    HashAgg(&'a executor::HashAggStats),
    Temp(&'a executor::SpillStats),
    Runs(u64, u64),
    Sets(&'a [Grouping]),
    Targets(&'a Action),
    Tuples([u64; 4]),
}

fn conjunction(terms: &[String]) -> String {
    if terms.len() == 1 {
        terms[0].clone()
    } else {
        format!("({})", terms.join(" AND "))
    }
}

impl Step {
    pub(super) fn details(&self, mut emit: impl FnMut(Detail<'_>)) {
        use Detail::*;
        if matches!(
            self.op,
            Operator::Scan { disabled: true, .. }
                | Operator::Join { disabled: true, .. }
                | Operator::Aggregate { disabled: true, .. }
        ) {
            emit(Flag("Disabled", true));
        }
        if !self.output.is_empty() {
            emit(List("Output", &self.output));
        }
        match &self.op {
            Operator::Modification(action) => {
                if !action.targets.is_empty() {
                    emit(Targets(action));
                }
                for field in &action.details {
                    match field {
                        ActionDetail::Text(key, value) => emit(Text(key, value)),
                        ActionDetail::Count(key, n) => emit(Count(key, *n)),
                        ActionDetail::Removed(key, n) => emit(RemovedCount(key, *n)),
                        ActionDetail::Arbiters(names) => {
                            emit(Names("Conflict Arbiter Indexes", names))
                        }
                    }
                }
                if let Some(counts) = action.tuples {
                    emit(Tuples(counts));
                }
            }
            Operator::Sample {
                method,
                percent,
                seed,
            } => {
                emit(Sampling(method, percent, seed.as_deref()));
            }
            Operator::Recursive(union) => {
                emit(Flag("Distinct", union.distinct));
                for (key, value) in &union.traversal {
                    emit(Text(key, value));
                }
            }
            Operator::BitmapIndex { condition, .. } => {
                if let Some(condition) = condition {
                    emit(Text("Index Cond", condition));
                }
            }
            Operator::Scan { index, .. } => {
                if let Some(index) = index {
                    if let Some(test) = &index.condition {
                        if index.bitmap {
                            emit(Text("Recheck Cond", test));
                            if let Some(n) = index.recheck_removed {
                                emit(Removed("Rows Removed by Index Recheck", n));
                            }
                        } else {
                            emit(Text("Index Cond", test));
                        }
                    }
                }
            }
            Operator::Memoize { keys, mode, cache } => {
                emit(Text("Cache Key", &keys.join(", ")));
                emit(Text("Cache Mode", mode));
                if let Some(cache) = cache {
                    emit(Cache(cache));
                }
            }
            Operator::Probe {
                strategy,
                condition,
                cache,
                ..
            } => {
                emit(Text("Strategy", strategy));
                emit(Text("Probe Cond", condition));
                if let Some(cache) = cache {
                    emit(Cache(cache));
                }
            }
            Operator::Function { call, .. } => {
                if let Some(call) = call {
                    emit(Text("Function Call", call));
                }
            }
            Operator::Gather {
                planned,
                launched,
                single,
                ..
            } => {
                emit(Count("Workers Planned", *planned as u64));
                if let Some(n) = launched {
                    emit(Count("Workers Launched", *n as u64));
                }
                if *single {
                    emit(Flag("Single Copy", true));
                }
            }
            Operator::Limit(ties) => {
                if !ties.is_empty() {
                    emit(List("With Ties", ties));
                }
            }
            Operator::LockRows {
                targets,
                mode,
                wait,
                skipped,
            } => {
                emit(Names("Row Marks", targets));
                emit(Text("Lock Mode", mode));
                emit(Text("Wait Policy", wait));
                if let Some(n) = skipped {
                    emit(Removed("Rows Skipped by Lock", *n));
                }
            }
            Operator::Window {
                definition,
                run,
                pass,
            } => {
                emit(Text("Window", definition));
                if !run.is_empty() {
                    emit(Text("Run Condition", &conjunction(run)));
                }
                if *pass {
                    emit(Flag("Pass Through", true));
                }
            }
            Operator::ReplacedAggregate(name) => emit(Text("Replaces", name)),
            Operator::Gate(test) => emit(Text("One-Time Filter", test)),
            Operator::EmptyJoin(names) => {
                emit(Text("Replaces", &format!("Join on {names}")));
                emit(Text("One-Time Filter", "false"));
            }
            Operator::EmptyScan(alias) => {
                emit(Text(
                    "Replaces",
                    &format!("Scan on {}", quote(alias.clone())),
                ));
                emit(Text("One-Time Filter", "false"));
            }
            Operator::Join {
                algorithm,
                unique,
                residual,
                rejected,
                ..
            } => {
                if *unique {
                    emit(Flag("Inner Unique", true));
                }
                let fallback = match algorithm {
                    Algorithm::Hash(keys) => {
                        emit(Text("Hash Cond", &conjunction(keys)));
                        Some("Hash Build Fallbacks")
                    }
                    Algorithm::Merge(keys) => {
                        if !keys.is_empty() {
                            emit(Text("Merge Cond", &conjunction(keys)));
                        }
                        None
                    }
                    Algorithm::NestedLoop {
                        ordered_lookup: Some(test),
                    } => {
                        emit(Text("Ordered Lookup Cond", test));
                        None
                    }
                    Algorithm::NestedLoop {
                        ordered_lookup: None,
                    } => Some("Materialize Fallbacks"),
                };
                if !residual.is_empty() {
                    emit(Text("Join Filter", &conjunction(residual)));
                    if let Some(n) = rejected {
                        emit(Removed("Rows Removed by Join Filter", *n));
                    }
                }
                if let Some(label) = fallback.filter(|_| self.fallbacks > 0) {
                    emit(Rescan(label, self.fallbacks));
                }
            }
            Operator::MergeOrder { keys, runs } => {
                emit(Text("Sort Mode", "If Needed"));
                emit(List("Sort Key", keys));
                if let Some((sorted, ordered)) = runs {
                    emit(Runs(*sorted, *ordered));
                }
            }
            Operator::MergeAppend(keys) => {
                if !keys.is_empty() {
                    emit(List("Sort Key", keys));
                }
            }
            Operator::Sort {
                keys,
                presorted,
                stats,
            } => {
                emit(List("Sort Key", keys));
                if *presorted > 0 {
                    emit(List("Presorted Key", &keys[..*presorted]));
                }
                if let Some(stats) = stats {
                    emit(Sort(stats));
                }
                if let Some(temp) = &self.temp {
                    emit(Temp(temp));
                }
            }
            Operator::Aggregate { sets, groups, .. } => {
                if let Some(stats) = &self.hash_agg {
                    emit(HashAgg(stats));
                }
                if let Some(temp) = &self.temp {
                    emit(Temp(temp));
                }
                if !sets.is_empty() {
                    emit(Sets(sets));
                }
                if !groups.is_empty() {
                    emit(List("Group Key", groups));
                }
            }
            Operator::Group(keys) => emit(List("Group Key", keys)),
            Operator::Membership { restrictions, .. } => {
                if !restrictions.is_empty() {
                    emit(Text("SubPlan Filter", &conjunction(restrictions)));
                }
                if self.fallbacks > 0 {
                    emit(Rescan("SubPlan Build Fallbacks", self.fallbacks));
                }
            }
            Operator::Materialize => {
                if self.fallbacks > 0 {
                    emit(Rescan("SubPlan Build Fallbacks", self.fallbacks));
                }
            }
            Operator::Hash => {
                if self.fallbacks > 0 {
                    emit(Count("Hash Build Fallbacks", self.fallbacks));
                }
            }
            Operator::WorkTable { .. }
            | Operator::Transition { .. }
            | Operator::Cte { .. }
            | Operator::BitmapCombine { .. }
            | Operator::Values(_)
            | Operator::Append { .. }
            | Operator::Result
            | Operator::ProjectSet
            | Operator::Unique
            | Operator::Subquery(_) => {}
            // A hashed DISTINCT or set operation reports the same lines
            // as a hashed aggregate.
            Operator::SetOp { .. } => {
                if let Some(stats) = &self.hash_agg {
                    emit(HashAgg(stats));
                }
                if let Some(temp) = &self.temp {
                    emit(Temp(temp));
                }
            }
        }
        if !self.filter.is_empty() {
            emit(Text("Filter", &conjunction(&self.filter)));
        }
    }
}
