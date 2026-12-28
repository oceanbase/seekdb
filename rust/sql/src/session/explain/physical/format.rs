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

use super::{
    details::Detail, Aggregation, Algorithm, Id, Operator, Plan, Role, Runtime, Step, TablePath,
};
use super::super::BufferReads;
use parser::query::PgExplainOptions;
use serde_json::{json, Value};
use sql_types::postgres::identifier::quote;

impl Runtime {
    fn json(self, plan: &mut Value, modification: bool) {
        match self.per_loop() {
            Runtime::Measured {
                rows,
                loops,
                removed,
                timing,
            } => {
                if let Some([startup, total]) = timing {
                    plan["Actual Startup Time"] = json!(startup);
                    plan["Actual Total Time"] = json!(total);
                }
                plan["Actual Rows"] =
                    if modification && rows.fract() == 0.0 {
                        json!(rows as u64)
                    } else {
                        json!(rows)
                    };
                plan["Actual Loops"] = json!(loops);
                if let Some(n) = removed {
                    plan["Rows Removed by Filter"] = json!(n);
                }
            }
            Runtime::NeverExecuted => {
                plan["Actual Rows"] = json!(0);
                plan["Actual Loops"] = json!(0);
            }
            Runtime::NotRequested | Runtime::Unavailable => {}
        }
    }
}

impl super::SortRun {
    fn json(&self, plan: &mut Value) {
        plan["Sort Method"] = json!(self.method);
        plan["Sort Space Used"] = json!(self.space_kb);
        plan["Sort Space Type"] = json!("Memory");
        if self.spilled {
            plan["Spilled"] = json!(true);
        }
    }
}

impl Step {
    // EXPLAIN IO describes read streams only. BUFFERS can also time
    // reads from index lookups and range scans without a prefetch stream.
    fn stream_io(&self, options: PgExplainOptions) -> Option<executor::ScanIo> {
        self.io.filter(|_| options.io && match &self.op {
            Operator::Scan { index: Some(key), .. } => key.bitmap,
            Operator::Scan { path: TablePath::Sequential, index: None, .. } => true,
            _ => false,
        })
    }

    fn label(&self) -> &'static str {
        match self.op {
            Operator::Modification(_) => "ModifyTable",
            Operator::Result
            | Operator::Membership { .. }
            | Operator::ReplacedAggregate(_)
            | Operator::Gate(_)
            | Operator::EmptyAggregate
            | Operator::EmptyScan(_)
            | Operator::EmptyJoin(_) => "Result",
            Operator::Window { .. } => "WindowAgg",
            Operator::ProjectSet => "ProjectSet",
            Operator::Sample { .. } => "Sample Scan",
            Operator::Subquery(_) => "Subquery Scan",
            Operator::Transition { .. } => "Named Tuplestore Scan",
            Operator::Cte { .. } => "CTE Scan",
            Operator::WorkTable { .. } => "WorkTable Scan",
            Operator::Recursive(_) => "Recursive Union",
            Operator::MergeOrder { .. } | Operator::Sort { presorted: 0, .. } => "Sort",
            Operator::Sort { .. } => "Incremental Sort",
            Operator::SetOp { .. } => "SetOp",
            Operator::Function { .. } => "Function Scan",
            Operator::Values(_) => "Values Scan",
            Operator::Append { .. } => "Append",
            Operator::MergeAppend(_) => "Merge Append",
            Operator::Unique => "Unique",
            Operator::Gather { merge: true, .. } => "Gather Merge",
            Operator::Gather { merge: false, .. } => "Gather",
            Operator::BitmapCombine { intersection: true } => "BitmapAnd",
            Operator::BitmapCombine {
                intersection: false,
            } => "BitmapOr",
            Operator::BitmapIndex { .. } => "Bitmap Index Scan",
            Operator::Scan {
                index: Some(ref index),
                ..
            } if index.bitmap => "Bitmap Heap Scan",
            Operator::Scan {
                index: Some(ref index),
                ..
            } => {
                if index.covering {
                    "Index Only Scan"
                } else {
                    "Index Scan"
                }
            }
            Operator::Scan {
                index: None, path, ..
            } => match path {
                TablePath::Sequential => "Seq Scan",
                TablePath::Lookup => "Primary Key Lookup",
                TablePath::Range => "Primary Key Range Scan",
            },
            Operator::Limit(_) => "Limit",
            Operator::LockRows { .. } => "LockRows",
            Operator::Group(_) => "Group",
            Operator::Aggregate { .. } => "Aggregate",
            Operator::Join {
                algorithm: Algorithm::Merge(_),
                ..
            } => "Merge Join",
            Operator::Join {
                algorithm: Algorithm::Hash(_) | Algorithm::ParallelHash(_),
                ..
            } => "Hash Join",
            Operator::Join {
                algorithm: Algorithm::NestedLoop { .. },
                ..
            } => "Nested Loop",
            Operator::Probe { kind, .. } => kind,
            Operator::Memoize { .. } => "Memoize",
            Operator::Materialize => "Materialize",
            Operator::Hash | Operator::ParallelHash => "Hash",
        }
    }
}

impl Role {
    pub(in crate::session::explain) fn annotate(&self, mut child: Value) -> Value {
        if let Some(title) = self.title() {
            child["Subplan Name"] = json!(title);
        }
        let relationship = match self {
            Role::Definition(_) | Role::CycleValues => "InitPlan",
            Role::Attached(name) => name.role(),
            Role::WriteInput => {
                child["Parallel Aware"] = json!(false);
                child["Async Capable"] = json!(false);
                child["Disabled"] = json!(false);
                "Outer"
            }
            Role::Outer => "Outer",
            Role::Inner => "Inner",
            Role::Member => "Member",
        };
        child["Parent Relationship"] = json!(relationship);
        child
    }

    pub(in crate::session::explain) fn title(&self) -> Option<String> {
        match self {
            Self::Definition(name) => Some(format!("CTE {name}")),
            Self::CycleValues => Some("CYCLE values".to_owned()),
            Self::Attached(name) => Some(name.title()),
            Self::WriteInput | Self::Outer | Self::Inner | Self::Member => None,
        }
    }
}

impl Plan {
    // Steps are stored children first. A scan owns the reads on its cursor.
    // An action or statement counter already includes all of its inputs.
    fn buffer_reads(&self, options: PgExplainOptions, statement: Option<BufferReads>) -> Vec<Option<BufferReads>> {
        if !options.buffers || !options.analyze {
            return Vec::new();
        }
        let timed = engine::io_timing_enabled();
        let mut samples: Vec<Option<BufferReads>> = Vec::with_capacity(self.steps.len());
        for step in &self.steps {
            let action = match &step.op {
                Operator::Modification(action) => action.reads,
                _ => None,
            };
            let reads = action.or_else(|| timed.then(|| {
                let mut reads = step.io.map(BufferReads::from).unwrap_or_default();
                for edge in &step.children {
                    if let Some(child) = samples[edge.child.0] {
                        reads += child;
                    }
                }
                reads
            }));
            samples.push(reads);
        }
        if let (Some(root), Some(reads)) = (samples.last_mut(), statement) {
            *root = Some(reads);
        }
        samples
    }

    pub(in crate::session) fn text_with_costs(
        &self,
        options: PgExplainOptions,
        reads: Option<BufferReads>,
    ) -> Vec<String> {
        let buffers = self.buffer_reads(options, reads);
        let mut todo = vec![(Id(self.steps.len() - 1), 0usize, &Role::Outer)];
        let mut lines = Vec::new();
        while let Some((id, mut indent, role)) = todo.pop() {
            let step = &self.steps[id.0];
            if let Some(title) = role.title() {
                lines.push(format!("{}{}", " ".repeat(indent - 4), title));
                indent += 2;
            }
            let mut line = if indent == 0 {
                String::new()
            } else {
                format!("{}->  ", " ".repeat(indent - 4))
            };
            match &step.op {
                Operator::Modification(action) => {
                    line.push_str(&format!("{} on ", action.operation));
                    if let Some(schema) = &action.schema {
                        line.push_str(&quote(schema.clone()));
                        line.push('.');
                    }
                    line.push_str(&quote(action.relation.clone()));
                    if let Some(alias) = &action.alias {
                        line.push(' ');
                        line.push_str(&quote(alias.clone()));
                    }
                }
                Operator::BitmapIndex { name, .. } => {
                    line.push_str(&format!("Bitmap Index Scan on {}", quote(name.clone())))
                }
                Operator::Cte { name, alias } | Operator::WorkTable { name, alias } => {
                    line.push_str(&format!("{} on {}", step.label(), quote(name.clone())));
                    if name != alias {
                        line.push(' ');
                        line.push_str(&quote(alias.clone()));
                    }
                }
                Operator::Function {
                    name,
                    schema,
                    alias,
                    ..
                } => {
                    line.push_str("Function Scan on ");
                    if let Some(schema) = schema {
                        line.push_str(&quote(schema.clone()));
                        line.push('.');
                    }
                    line.push_str(&quote(name.as_ref().unwrap_or(alias).clone()));
                    if name.as_ref().is_some_and(|name| alias != name) {
                        line.push(' ');
                        line.push_str(&quote(alias.clone()));
                    }
                }
                Operator::Values(alias) => {
                    line.push_str(&format!("Values Scan on {}", quote(alias.clone())))
                }
                Operator::SetOp { command, hashed } => {
                    if *hashed {
                        line.push_str("Hash");
                    }
                    line.push_str(&format!("SetOp {}", command.command()));
                }
                Operator::Subquery(alias) => {
                    line.push_str(&format!("Subquery Scan on {}", quote((*alias).to_owned())));
                }
                Operator::Scan {
                    name,
                    alias,
                    schema,
                    index,
                    parallel,
                    ..
                } => {
                    if *parallel {
                        line.push_str("Parallel ");
                    }
                    line.push_str(step.label());
                    if let Some(index) = index.as_ref().filter(|idx| !idx.bitmap) {
                        if index.backward {
                            line.push_str(" Backward");
                        }
                        line.push_str(" using ");
                        line.push_str(&quote(index.name.clone()));
                    }
                    line.push_str(" on ");
                    if let Some(schema) = schema {
                        line.push_str(&quote((*schema).to_owned()));
                        line.push('.');
                    }
                    line.push_str(&quote(name.clone()));
                    if name != alias {
                        line.push(' ');
                        line.push_str(&quote(alias.clone()));
                    }
                }
                Operator::Join {
                    kind, algorithm, ..
                } if *kind != "Inner" => {
                    let method = match algorithm {
                        Algorithm::Merge(_) => "Merge",
                        Algorithm::Hash(_) => "Hash",
                        Algorithm::ParallelHash(_) => "Parallel Hash",
                        Algorithm::NestedLoop { .. } => "Nested Loop",
                    };
                    line.push_str(&format!("{method} {kind} Join"))
                }
                Operator::Aggregate {
                    phase, strategy, ..
                } => {
                    match phase {
                        super::aggregate::Phase::Partial => line.push_str("Partial "),
                        super::aggregate::Phase::Finalize => line.push_str("Finalize "),
                        super::aggregate::Phase::Simple => {}
                    }
                    line.push_str(match strategy {
                        Aggregation::Plain => "Aggregate",
                        Aggregation::Sorted => "GroupAggregate",
                        Aggregation::Hashed => "HashAggregate",
                        Aggregation::Mixed => "MixedAggregate",
                    });
                }
                Operator::Append { parallel: true } => line.push_str("Parallel Append"),
                Operator::ParallelHash => line.push_str("Parallel Hash"),
                _ => line.push_str(step.label()),
            }
            if let Some(estimate) = step.estimate.filter(|_| options.costs) {
                line.push_str(&format!(
                    "  (cost={:.2}..{:.2} rows={} width={})",
                    estimate.startup, estimate.total, estimate.rows, estimate.width
                ));
            }
            let mut rejected = None;
            match step.runtime.per_loop() {
                Runtime::NeverExecuted => line.push_str(" (never executed)"),
                Runtime::Measured {
                    rows,
                    loops,
                    removed,
                    timing,
                } => {
                    line.push_str(" (actual");
                    if let Some([startup, total]) = timing {
                        line.push_str(&format!(" time={startup:.3}..{total:.3}"));
                    }
                    line.push_str(&format!(" rows={rows:.2} loops={loops})"));
                    rejected = removed.filter(|n| *n > 0.0);
                }
                Runtime::NotRequested | Runtime::Unavailable => {}
            }
            lines.push(line);
            let detail = " ".repeat(indent + 2);
            step.details(|field| {
                use Detail::*;
                let value = match field {
                    Text(key, value) => format!("{key}: {value}"),
                    List("Group Key", []) | RemovedCount(_, 0) => return,
                    List(key, items) => format!("{key}: {}", items.join(", ")),
                    Names(key, names) => {
                        let names = names.iter().cloned().map(quote).collect::<Vec<_>>();
                        format!("{key}: {}", names.join(", "))
                    }
                    Flag(key, value) => format!("{key}: {value}"),
                    Count(key, n) | RemovedCount(key, n) => format!("{key}: {n}"),
                    Removed(_, n) if n == 0.0 => return,
                    Removed(key, n) => format!("{key}: {n:.0}"),
                    Rescan(key, n) => format!("{key}: {n} (rescan)"),
                    Sampling(method, percent, seed) => {
                        let mut sampling = format!("Sampling: {method} ({percent})");
                        if let Some(seed) = seed {
                            sampling.push_str(&format!(" REPEATABLE ({seed})"));
                        }
                        sampling
                    }
                    Cache(c) => format!(
                        "Hits: {}  Misses: {}  Overflows: {}",
                        c.hits, c.misses, c.overflows
                    ),
                    Storage(medium, kb) => format!("Storage: {medium}  Maximum Storage: {kb}kB"),
                    Runs(sorted, ordered) => {
                        format!("Sort Runs: {sorted}  Presorted Runs: {ordered}")
                    }
                    Sort(stats) => {
                        let storage = if stats.spilled { " (spilled)" } else { "" };
                        format!(
                            "Sort Method: {}  Memory: {}kB{storage}",
                            stats.method, stats.space_kb
                        )
                    }
                    Targets(action) => {
                        for leaf in &action.targets {
                            let schema = leaf
                                .schema
                                .clone()
                                .map(|s| format!("{}.", quote(s)))
                                .unwrap_or_default();
                            lines.push(format!(
                                "{detail}{} on {schema}{} {}",
                                action.operation,
                                quote(leaf.name.clone()),
                                quote(leaf.alias.clone())
                            ));
                        }
                        return;
                    }
                    Tuples(counts) => {
                        let values = ["inserted", "updated", "deleted", "skipped"]
                            .into_iter()
                            .zip(counts)
                            .filter(|(_, n)| *n != 0)
                            .map(|(key, n)| format!("{key}={n}"))
                            .collect::<Vec<_>>();
                        if !values.is_empty() {
                            lines.push(format!("{detail}Tuples: {}", values.join(" ")));
                        }
                        return;
                    }
                    Sets(sets) => {
                        for set in sets {
                            if !set.sort.is_empty() {
                                lines.push(format!("{detail}Sort Key: {}", set.sort.join(", ")));
                            }
                            let label = if set.hash { "Hash Key" } else { "Group Key" };
                            let keys = if set.keys.is_empty() {
                                "()".to_owned()
                            } else {
                                set.keys.join(", ")
                            };
                            lines.push(format!("{detail}{label}: {keys}"));
                        }
                        return;
                    }
                };
                lines.push(format!("{detail}{value}"));
            });
            if let Some(n) = rejected {
                lines.push(format!("{detail}Rows Removed by Filter: {n:.0}"));
            }
            if let Some(io) = step.stream_io(options) {
                // The synchronous reader has no prefetch queue. One block
                // request at a time waits for completion on the calling worker.
                lines.push(format!("{detail}Prefetch: avg=0.00 max=0 capacity=0"));
                if io.requests != 0 {
                    lines.push(format!(
                        "{detail}I/O: count={} waits={} size={:.2} in-progress=1.00",
                        io.requests, io.requests, io.blocks as f64 / io.requests as f64,
                    ));
                }
            }
            if let Some(Some(reads)) = buffers.get(id.0) {
                reads.text(&detail, |line| lines.push(line));
            }
            todo.extend(
                step.children
                    .iter()
                    .rev()
                    .map(|edge| (edge.child, indent + 6, &edge.role)),
            );
        }
        lines
    }

    pub(in crate::session) fn json_with_costs(&self, options: PgExplainOptions, reads: Option<BufferReads>) -> Value {
        let buffers = self.buffer_reads(options, reads);
        let steps = &self.steps;
        let mut plans: Vec<Value> = Vec::with_capacity(steps.len());
        for (index, step) in steps.iter().enumerate() {
            let mut plan = json!({});
            if let Some(Some(reads)) = buffers.get(index) {
                reads.json(&mut plan);
            }
            if let Some(io) = step.stream_io(options) {
                plan["Average Prefetch Distance"] = json!(0.0);
                plan["Max Prefetch Distance"] = json!(0);
                plan["Prefetch Capacity"] = json!(0);
                plan["I/O Count"] = json!(io.requests);
                plan["I/O Waits"] = json!(io.requests);
                plan["Average I/O Size"] = json!(io.blocks as f64 / io.requests.max(1) as f64);
                plan["Average I/Os In Progress"] = json!(if io.requests == 0 { 0.0 } else { 1.0 });
            }
            step.details(|field| {
                use Detail::*;
                match field {
                    Text(key, value) => plan[key] = json!(value),
                    List(key, items) | Names(key, items) => plan[key] = json!(items),
                    Flag(key, value) => plan[key] = json!(value),
                    Count(key, n) | RemovedCount(key, n) => plan[key] = json!(n),
                    Removed(key, n) => plan[key] = json!(n),
                    Rescan(key, n) => {
                        plan[key] = json!(n);
                        plan["Fallback Strategy"] = json!("Rescan");
                    }
                    Sampling(method, percent, seed) => {
                        plan["Sampling Method"] = json!(method);
                        plan["Sampling Parameters"] = json!([percent]);
                        if let Some(seed) = seed {
                            plan["Repeatable Seed"] = json!(seed);
                        }
                    }
                    Cache(c) => {
                        plan["Cache Hits"] = json!(c.hits);
                        plan["Cache Misses"] = json!(c.misses);
                        plan["Cache Overflows"] = json!(c.overflows);
                    }
                    Storage(medium, kb) => {
                        plan["Storage"] = json!(medium);
                        plan["Maximum Storage"] = json!(kb);
                    }
                    Runs(sorted, ordered) => {
                        plan["Sort Runs"] = json!(sorted);
                        plan["Presorted Runs"] = json!(ordered);
                    }
                    Sort(stats) => stats.json(&mut plan),
                    Targets(action) => {
                        plan["Target Tables"] = Value::Array(
                            action
                                .targets
                                .iter()
                                .map(|leaf| {
                                    let mut target =
                                        json!({"Relation Name":leaf.name, "Alias":leaf.alias});
                                    if let Some(schema) = &leaf.schema {
                                        target["Schema"] = json!(schema);
                                    }
                                    target
                                })
                                .collect(),
                        );
                    }
                    Tuples(counts) => {
                        for (key, n) in [
                            "Tuples Inserted",
                            "Tuples Updated",
                            "Tuples Deleted",
                            "Tuples Skipped",
                        ]
                        .into_iter()
                        .zip(counts)
                        {
                            plan[key] = json!(n);
                        }
                    }
                    Sets(sets) => {
                        plan["Grouping Sets"] = Value::Array(
                            sets.iter()
                                .map(|set| {
                                    let mut entry = json!({});
                                    if !set.sort.is_empty() {
                                        entry["Sort Key"] = json!(set.sort);
                                    }
                                    entry[if set.hash { "Hash Keys" } else { "Group Keys" }] =
                                        json!([set.keys]);
                                    entry
                                })
                                .collect(),
                        );
                    }
                }
            });
            match &step.op {
                Operator::Modification(action) => {
                    plan["Operation"] = json!(action.operation);
                    plan["Parallel Aware"] = json!(false);
                    plan["Async Capable"] = json!(false);
                    if let Some(schema) = &action.schema {
                        plan["Schema"] = json!(schema);
                    }
                    plan["Relation Name"] = json!(action.relation);
                    plan["Alias"] = json!(action.alias.as_ref().unwrap_or(&action.relation));
                    plan["Disabled"] = json!(false);
                }
                Operator::BitmapIndex { name, .. } => plan["Index Name"] = json!(name),
                Operator::SetOp { command, hashed } => {
                    plan["Command"] = json!(command.command());
                    plan["Strategy"] = json!(if *hashed { "Hashed" } else { "Sorted" });
                }
                Operator::Transition { name, alias } => {
                    plan["Tuplestore Name"] = json!(name);
                    plan["Alias"] = json!(alias);
                }
                Operator::Cte { name, alias } | Operator::WorkTable { name, alias } => {
                    plan["CTE Name"] = json!(name);
                    plan["Alias"] = json!(alias);
                }
                Operator::Function {
                    name,
                    schema,
                    alias,
                    ..
                } => {
                    if let Some(name) = name {
                        plan["Function Name"] = json!(name);
                    }
                    plan["Alias"] = json!(alias);
                    if let Some(schema) = schema {
                        plan["Schema"] = json!(schema);
                    }
                }
                Operator::Values(alias) | Operator::Subquery(alias) => plan["Alias"] = json!(alias),
                Operator::Append { parallel } => {
                    if *parallel {
                        plan["Parallel Aware"] = json!(true);
                    }
                }
                Operator::Scan {
                    name,
                    alias,
                    schema,
                    index,
                    parallel,
                    ..
                } => {
                    if *parallel {
                        plan["Parallel Aware"] = json!(true);
                    }
                    if let Some(index) = index.as_ref().filter(|idx| !idx.bitmap) {
                        plan["Index Name"] = json!(index.name);
                        plan["Scan Direction"] = json!(if index.backward {
                            "Backward"
                        } else {
                            "Forward"
                        });
                    }
                    plan["Relation Name"] = json!(name);
                    plan["Alias"] = json!(alias);
                    if let Some(schema) = schema {
                        plan["Schema"] = json!(schema);
                    }
                }
                Operator::Join { kind, algorithm, .. } => {
                    plan["Join Type"] = json!(kind);
                    if matches!(algorithm, Algorithm::ParallelHash(_)) {
                        plan["Parallel Aware"] = json!(true);
                    }
                }
                Operator::ParallelHash => plan["Parallel Aware"] = json!(true),
                Operator::Aggregate {
                    phase, strategy, ..
                } => {
                    plan["Partial Mode"] = json!(match phase {
                        super::aggregate::Phase::Simple => "Simple",
                        super::aggregate::Phase::Partial => "Partial",
                        super::aggregate::Phase::Finalize => "Finalize",
                    });
                    plan["Strategy"] = json!(match strategy {
                        Aggregation::Plain => "Plain",
                        Aggregation::Sorted => "Sorted",
                        Aggregation::Hashed => "Hashed",
                        Aggregation::Mixed => "Mixed",
                    });
                }
                Operator::Result
                | Operator::Sample { .. }
                | Operator::ProjectSet
                | Operator::Unique
                | Operator::Materialize
                | Operator::Hash
                | Operator::BitmapCombine { .. }
                | Operator::Window { .. }
                | Operator::ReplacedAggregate(_)
                | Operator::Gate(_)
                | Operator::EmptyAggregate
                | Operator::EmptyJoin(_)
                | Operator::EmptyScan(_)
                | Operator::Gather { .. }
                | Operator::Recursive(_)
                | Operator::Probe { .. }
                | Operator::Memoize { .. }
                | Operator::MergeOrder { .. }
                | Operator::MergeAppend(_)
                | Operator::Sort { .. }
                | Operator::Membership { .. }
                | Operator::Group(_)
                | Operator::Limit(_)
                | Operator::LockRows { .. } => {}
            }
            plan["Node Type"] = Value::from(step.label());
            if let Some(estimate) = step.estimate.filter(|_| options.costs) {
                plan["Startup Cost"] = json!(estimate.startup);
                plan["Total Cost"] = json!(estimate.total);
                plan["Plan Rows"] = json!(estimate.rows);
                plan["Plan Width"] = json!(estimate.width);
            }
            step.runtime.json(&mut plan, matches!(step.op, Operator::Modification(_)));
            if options.verbose && options.analyze && !step.workers.is_empty() {
                plan["Workers"] = Value::Array(step.workers.iter().map(|run| {
                    let mut worker = json!({"Worker Number": run.number});
                    run.runtime.json(&mut worker, false);
                    if let Some(sort) = &run.sort {
                        sort.json(&mut worker);
                    }
                    if options.buffers {
                        run.reads.json(&mut worker);
                    }
                    worker
                }).collect());
            }
            if !step.children.is_empty() {
                plan["Plans"] = Value::Array(Self::children_json(step, &mut plans));
            }
            plans.push(plan);
        }
        plans.pop().expect("a description has a root")
    }

    fn children_json(step: &Step, plans: &mut [Value]) -> Vec<Value> {
        step.children
            .iter()
            .map(|edge| edge.role.annotate(plans[edge.child.0].take()))
            .collect()
    }
}
