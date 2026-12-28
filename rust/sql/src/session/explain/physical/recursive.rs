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

//! A recursive node owns its queue and fixed-table access. Only the
//! anchor is a separate physical child in the executor.
use super::{
    expressions, Access, Algorithm, Description, Edge, Input, Label, Node, Operator, Origins, Plan,
    Role, Runtime, Slots, Source, Step,
};
use physical_expr::PhysicalExpr;
use sql_types::postgres::identifier::quote;
use std::sync::{Arc, Weak};

pub(super) struct Origin {
    key: Weak<PhysicalExpr>,
    name: String,
    alias: String,
    columns: Vec<String>,
}

impl Origin {
    pub(super) fn capture(
        key: &Arc<PhysicalExpr>,
        work: &optimizer::WorkTable<'_>,
        columns: &[query::TargetEntry<'_>],
    ) -> Option<Self> {
        let text = |v: &[u8]| std::str::from_utf8(v).ok().map(str::to_owned);
        let names = columns
            .iter()
            .enumerate()
            .map(|(i, col)| {
                let label = work
                    .columns
                    .get(i)
                    .map_or(col.display_name.as_ref(), |name| name.as_ref());
                Some(quote(text(label)?))
            })
            .collect::<Option<_>>()?;
        Some(Self {
            key: Arc::downgrade(key),
            name: text(&work.name)?,
            alias: text(work.alias.as_deref().unwrap_or(&work.name))?,
            columns: names,
        })
    }
}

#[derive(PartialEq)]
pub(super) struct Union {
    pub distinct: bool,
    pub traversal: Vec<(&'static str, String)>,
}

impl Union {
    fn new(
        distinct: bool,
        traversal: Option<&physical_expr::traversal::Traversal>,
        columns: &[String],
    ) -> Option<Self> {
        let mut union = Union {
            distinct,
            traversal: Vec::new(),
        };
        if let Some(state) = traversal {
            let keys = |key: &physical_expr::traversal::TraversalKey| {
                Some(
                    key.slots()
                        .iter()
                        .map(|&i| columns.get(i).map(String::as_str))
                        .collect::<Option<Vec<_>>>()?
                        .join(", "),
                )
            };
            if let Some((key, breadth)) = &state.search {
                union.traversal.push((
                    if *breadth {
                        "Search Breadth First By"
                    } else {
                        "Search Depth First By"
                    },
                    keys(key)?,
                ));
            }
            if let Some(cycle) = &state.cycle {
                union.traversal.push(("Cycle", keys(&cycle.key)?));
            }
        }
        Some(union)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Part {
    Work,
    Base,
    Step,
}

impl Part {
    pub(super) fn runtime(
        self,
        node: &Node,
        metrics: &executor::PlanMetrics,
        step: &mut Step,
    ) -> Runtime {
        let Some(stats) = metrics.recursive(node) else {
            return if metrics.get(node).is_some_and(|s| s.loops > 0) {
                Runtime::Unavailable
            } else {
                Runtime::NeverExecuted
            };
        };
        let loops = if matches!(self, Self::Base) {
            stats.base.loops
        } else {
            stats.work.loops
        };
        if loops == 0 {
            return Runtime::NeverExecuted;
        }
        match self {
            Self::Work => Runtime::measured(stats.work.rows, loops, None),
            Self::Base => Runtime::measured(stats.base.rows, loops, None),
            Self::Step => {
                if let Operator::Join { rejected, .. } = &mut step.op {
                    *rejected = Some(stats.rejected as f64 / loops as f64);
                }
                Runtime::measured(
                    stats.produced,
                    loops,
                    (!step.filter.is_empty()).then_some(stats.rejected),
                )
            }
        }
    }
}

impl<'a> Description<'a> {
    pub(super) fn recursive(
        &mut self,
        access: &Access<'_>,
        origins: &Origins,
        node: &'a Node,
        inputs: &mut Vec<Input>,
        outer: Option<&Slots>,
    ) -> Option<Input> {
        let Node::Recursive {
            lookup,
            joined,
            distinct,
            predicates,
            expressions,
            traversal,
            parent_width,
            ..
        } = node
        else {
            return None;
        };
        let key = Arc::downgrade(expressions.first()?);
        let origin = origins.work_tables.iter().find(|o| o.key.ptr_eq(&key))?;
        let base = if let Some((position, _)) = joined {
            Some((*position, inputs.pop()?))
        } else {
            None
        };
        let mut anchor = inputs.pop()?;
        // Binding requires the same type on both arms. Unlike a join the
        // recursive term never consumes the seed's literal slot directly.
        if self.verbose && self.pending.contains_key(&anchor.id.0) {
            for (slot, expression) in anchor.slots.iter_mut().zip(expressions) {
                if let Some(label @ Label::Constant(_)) = slot {
                    label.resolve_constant(access, expression.result_type())?;
                }
            }
            self.describe_output(anchor.id, &anchor.slots);
        }
        let alias = self.aliases.allocate(&origin.alias, 0);
        let columns = |alias: &str| {
            origin
                .columns
                .iter()
                .map(|name| {
                    Some(Label::Plain(format!(
                        "{}.{}",
                        quote(alias.to_owned()),
                        name
                    )))
                })
                .collect::<Slots>()
        };
        let output = columns(&origin.name);
        let mut work = columns(&alias);
        work.truncate(expressions.len());
        if work.len() != expressions.len() || anchor.slots.len() != work.len() {
            return None;
        }
        let scan = Operator::WorkTable {
            name: origin.name.clone(),
            alias,
        };
        let mut row = outer.cloned().unwrap_or_default();
        if row.len() != *parent_width {
            return None;
        }
        // Match the executor's input tuple, independently of the probe order.
        if let Some((0, table)) = &base {
            row.extend_from_slice(&table.slots);
        }
        row.extend_from_slice(&work);
        if let Some((1, table)) = &base {
            row.extend_from_slice(&table.slots);
        }
        let filters = expressions::predicates(access, predicates, &row, outer)?;
        let source = Source::Recursive(node, Part::Step);
        let step = if let Some((_, table)) = base {
            let ordered_lookup = if let Some((fixed, queued)) = lookup {
                let left = work.get(*queued)?.as_ref()?.text()?;
                let right = table.slots.get(*fixed)?.as_ref()?.text()?;
                Some(format!("({left} = {right})"))
            } else {
                None
            };
            let queue = self.step(scan, Source::Recursive(node, Part::Work), vec![]);
            if self.verbose {
                self.describe_output(queue, &work);
            }
            self.step(
                Operator::Join {
                    kind: "Inner",
                    algorithm: Algorithm::NestedLoop { ordered_lookup },
                    residual: filters,
                    disabled: false,
                    prefilter: None,
                    unique: false,
                    rejected: None,
                },
                source,
                vec![queue, table.id],
            )
        } else {
            let step = self.step(scan, source, vec![]);
            self.steps[step.0].filter = filters;
            step
        };
        if self.verbose {
            self.steps[step.0].output = expressions
                .iter()
                .map(|expr| expressions::term(access, expr, &row, outer, 0))
                .collect::<Option<_>>()?;
        }
        let union = Union::new(*distinct, traversal.as_deref(), &origin.columns)?;
        let result = self.push(
            Operator::Recursive(union),
            Source::Node(node),
            vec![anchor.id, step],
            output,
        );
        if self.verbose {
            self.describe_output(result.id, &result.slots);
        }
        Some(result)
    }
}

impl Runtime {
    fn combine(self, other: Self) -> Self {
        use Runtime::*;
        match (self, other) {
            (NeverExecuted, x) | (x, NeverExecuted) => x,
            (NotRequested, NotRequested) => NotRequested,
            (
                Measured {
                    rows: a,
                    loops: n,
                    removed: left,
                    timing: first,
                },
                Measured {
                    rows: b,
                    loops: m,
                    removed: right,
                    timing: second,
                },
            ) => Measured {
                rows: a + b,
                loops: n + m,
                removed: left.zip(right).map(|(x, y)| x + y),
                timing: first.zip(second).and_then(|([a, b], [c, d])| {
                    Some([a.checked_add(c)?, b.checked_add(d)?])
                }),
            },
            _ => Unavailable,
        }
    }
}

impl Operator {
    fn same_iteration(&self, next: &Self) -> bool {
        use Operator::*;
        match (self, next) {
            (MergeOrder { keys: a, .. }, MergeOrder { keys: b, .. }) => a == b,
            (
                Memoize {
                    keys: a, mode: x, ..
                },
                Memoize {
                    keys: b, mode: y, ..
                },
            ) => a == b && x == y,
            (
                Probe {
                    kind: a,
                    strategy: x,
                    condition: p,
                    ..
                },
                Probe {
                    kind: b,
                    strategy: y,
                    condition: q,
                    ..
                },
            ) => a == b && x == y && p == q,
            _ => self == next,
        }
    }

    fn add_iteration(&mut self, next: Self) {
        use Operator::*;
        match (self, next) {
            (MergeOrder { runs: total, .. }, MergeOrder { runs: sample, .. }) => {
                if let Some((sorted, presorted)) = sample {
                    let (a, b) = total.get_or_insert_default();
                    *a += sorted;
                    *b += presorted;
                }
            }
            (Memoize { cache: total, .. }, Memoize { cache: sample, .. })
            | (Probe { cache: total, .. }, Probe { cache: sample, .. }) => {
                if let Some(c) = sample {
                    let stats = total.get_or_insert_default();
                    stats.hits += c.hits;
                    stats.misses += c.misses;
                    stats.overflows += c.overflows;
                }
            }
            _ => {}
        }
    }
}

/// Each visit can produce a different physical tree. Only collapse
/// equivalent observations, preserving a changed access path as a new arm.
pub(in crate::session::explain) struct Iterations {
    seed: Plan,
    marks: Option<Plan>,
    steps: Vec<Plan>,
}

impl Iterations {
    pub(in crate::session::explain) fn new(seed: Plan) -> Self {
        Self {
            seed,
            marks: None,
            steps: Vec::new(),
        }
    }
    pub(in crate::session::explain) fn marks(&mut self, plan: Plan) {
        self.marks = Some(plan);
    }
    pub(in crate::session::explain) fn record(&mut self, plan: Plan) {
        let Some(prior) = self.steps.last_mut().filter(|previous| {
            previous.steps.len() == plan.steps.len()
                && previous.steps.iter().zip(&plan.steps).all(|(a, b)| {
                    a.op.same_iteration(&b.op)
                        && a.children == b.children
                        && a.filter == b.filter
                        && a.output == b.output
                })
        }) else {
            self.steps.push(plan);
            return;
        };
        for (a, b) in prior.steps.iter_mut().zip(plan.steps) {
            a.op.add_iteration(b.op);
            a.runtime = a.runtime.combine(b.runtime);
            a.fallbacks += b.fallbacks;
            if let Some(sample) = b.io {
                let total = a.io.get_or_insert_default();
                *total += sample;
            }
        }
    }
    pub(in crate::session::explain) fn finish(
        self,
        distinct: bool,
        traversal: &physical_expr::traversal::Traversal,
        result: &crate::rows::CommonRows,
        analyze: bool,
        verbose: bool,
    ) -> Option<Plan> {
        let columns = result
            .columns
            .iter()
            .map(|c| Some(quote(std::str::from_utf8(&c.name).ok()?.to_owned())))
            .collect::<Option<Vec<_>>>()?;
        let op = Operator::Recursive(Union::new(distinct, Some(traversal), &columns)?);
        let mut steps = Vec::new();
        let mut children = Vec::new();
        if let Some(marks) = self.marks {
            children.push(Edge {
                child: marks.append(&mut steps),
                role: Role::CycleValues,
            });
        }
        children.push(Edge {
            child: self.seed.append(&mut steps),
            role: Role::Outer,
        });
        for term in self.steps {
            children.push(Edge {
                child: term.append(&mut steps),
                role: Role::Inner,
            });
        }
        let runtime = if analyze {
            Runtime::measured(result.rows.len() as u64, 1, None)
        } else {
            Runtime::NotRequested
        };
        steps.push(Step {
            op,
            children,
            estimate: None,
            memory: Default::default(),
            io: None,
            workers: Vec::new(),
            runtime,
            filter: vec![],
            output: if verbose { columns } else { vec![] },
            fallbacks: 0,
        });
        Some(Plan { steps })
    }
}
