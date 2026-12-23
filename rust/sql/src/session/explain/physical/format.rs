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
    ActionDetail, Aggregation, Algorithm, Id, Operator, Plan, Role, Runtime, Step, TablePath,
};
use serde_json::{json, Value};
use sql_types::postgres::identifier::quote;

impl Algorithm {
    fn fallback_label(&self) -> Option<&'static str> {
        match self {
            Self::Merge(_)
            | Self::NestedLoop {
                ordered_lookup: Some(_),
            } => None,
            Self::Hash(_) => Some("Hash Build Fallbacks"),
            Self::NestedLoop { .. } => Some("Materialize Fallbacks"),
        }
    }
}

impl Step {
    fn label(&self) -> &'static str {
        match self.op {
            Operator::Modification(_) => "ModifyTable",
            Operator::Result
            | Operator::Membership { .. }
            | Operator::ReplacedAggregate(_)
            | Operator::Gate(_)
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
                algorithm: Algorithm::Hash(_),
                ..
            } => "Hash Join",
            Operator::Join {
                algorithm: Algorithm::NestedLoop { .. },
                ..
            } => "Nested Loop",
            Operator::Probe { kind, .. } => kind,
            Operator::Memoize { .. } => "Memoize",
            Operator::Materialize => "Materialize",
            Operator::Hash => "Hash",
        }
    }
}

fn conjunction(terms: &[String]) -> String {
    if terms.len() == 1 {
        terms[0].clone()
    } else {
        format!("({})", terms.join(" AND "))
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
    pub(in crate::session) fn text(&self) -> Vec<String> {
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
                    line.push_str(&quote(name.clone()));
                    if alias != name {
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
                _ => line.push_str(step.label()),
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
            if matches!(
                step.op,
                Operator::Scan { disabled: true, .. }
                    | Operator::Join { disabled: true, .. }
                    | Operator::Aggregate { disabled: true, .. }
            ) {
                lines.push(format!("{detail}Disabled: true"));
            }
            if !step.output.is_empty() {
                lines.push(format!("{detail}Output: {}", step.output.join(", ")));
            }
            match &step.op {
                Operator::Modification(action) => {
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
                    for field in &action.details {
                        let value = match field {
                            ActionDetail::Text(key, text) => format!("{key}: {text}"),
                            ActionDetail::Removed(_, 0) => continue,
                            ActionDetail::Count(key, n) | ActionDetail::Removed(key, n) => {
                                format!("{key}: {n}")
                            }
                            ActionDetail::Arbiters(names) => {
                                let names = names.iter().cloned().map(quote).collect::<Vec<_>>();
                                format!("Conflict Arbiter Indexes: {}", names.join(", "))
                            }
                        };
                        lines.push(format!("{detail}{value}"));
                    }
                    if let Some(counts) = action.tuples {
                        let values = ["inserted", "updated", "deleted", "skipped"]
                            .into_iter()
                            .zip(counts)
                            .filter(|(_, n)| *n != 0)
                            .map(|(key, n)| format!("{key}={n}"))
                            .collect::<Vec<_>>();
                        if !values.is_empty() {
                            lines.push(format!("{detail}Tuples: {}", values.join(" ")));
                        }
                    }
                }
                Operator::Recursive(union) => {
                    lines.push(format!("{detail}Distinct: {}", union.distinct));
                    for (key, value) in &union.traversal {
                        lines.push(format!("{detail}{key}: {value}"));
                    }
                }
                Operator::Sample {
                    method,
                    percent,
                    seed,
                } => {
                    let mut sampling = format!("{detail}Sampling: {method} ({percent})");
                    if let Some(seed) = seed {
                        sampling.push_str(&format!(" REPEATABLE ({seed})"));
                    }
                    lines.push(sampling);
                }
                Operator::BitmapIndex { condition, .. } => {
                    if let Some(condition) = condition {
                        lines.push(format!("{detail}Index Cond: {condition}"))
                    }
                }
                Operator::Scan {
                    index: Some(idx), ..
                } => {
                    if let Some(condition) = &idx.condition {
                        let label = if idx.bitmap {
                            "Recheck Cond"
                        } else {
                            "Index Cond"
                        };
                        lines.push(format!("{detail}{label}: {condition}"));
                        if let Some(n) = idx.recheck_removed.filter(|n| *n > 0.0) {
                            lines.push(format!("{detail}Rows Removed by Index Recheck: {n:.0}"));
                        }
                    }
                }
                _ => {}
            }
            if let Operator::Memoize { keys, mode, .. } = &step.op {
                lines.push(format!("{detail}Cache Key: {}", keys.join(", ")));
                lines.push(format!("{detail}Cache Mode: {mode}"));
            }
            if let Operator::Probe {
                strategy,
                condition,
                ..
            } = &step.op
            {
                lines.push(format!("{detail}Strategy: {strategy}"));
                lines.push(format!("{detail}Probe Cond: {condition}"));
            }
            if matches!(step.op, Operator::Hash) && step.fallbacks > 0 {
                lines.push(format!("{detail}Hash Build Fallbacks: {}", step.fallbacks));
            }
            if let Operator::Memoize { cache, .. } | Operator::Probe { cache, .. } = &step.op {
                if let Some(c) = cache {
                    lines.push(format!(
                        "{detail}Hits: {}  Misses: {}  Overflows: {}",
                        c.hits, c.misses, c.overflows
                    ));
                }
            }
            if let Operator::Function {
                call: Some(call), ..
            } = &step.op
            {
                lines.push(format!("{detail}Function Call: {call}"));
            }
            if let Operator::Gather {
                planned,
                launched,
                single,
                ..
            } = &step.op
            {
                lines.push(format!("{detail}Workers Planned: {planned}"));
                if let Some(n) = launched {
                    lines.push(format!("{detail}Workers Launched: {n}"));
                }
                if *single {
                    lines.push(format!("{detail}Single Copy: true"));
                }
            }
            if let Operator::Limit(ties) = &step.op {
                if !ties.is_empty() {
                    lines.push(format!("{detail}With Ties: {}", ties.join(", ")));
                }
            }
            if let Operator::LockRows {
                targets,
                mode,
                wait,
                skipped,
            } = &step.op
            {
                let names = targets.iter().cloned().map(quote).collect::<Vec<_>>();
                lines.push(format!("{detail}Row Marks: {}", names.join(", ")));
                lines.push(format!("{detail}Lock Mode: {mode}"));
                lines.push(format!("{detail}Wait Policy: {wait}"));
                if let Some(n) = skipped.filter(|n| *n > 0.0) {
                    lines.push(format!("{detail}Rows Skipped by Lock: {n:.0}"));
                }
            }
            if let Operator::Window {
                definition,
                run,
                pass,
            } = &step.op
            {
                lines.push(format!("{detail}Window: {definition}"));
                if !run.is_empty() {
                    lines.push(format!("{detail}Run Condition: {}", conjunction(run)));
                }
                if *pass {
                    lines.push(format!("{detail}Pass Through: true"));
                }
            }
            if let Operator::ReplacedAggregate(replaced) = step.op {
                lines.push(format!("{detail}Replaces: {replaced}"));
            }
            if let Operator::Gate(test) = &step.op {
                lines.push(format!("{detail}One-Time Filter: {test}"));
            }
            if let Operator::EmptyJoin(names) = &step.op {
                lines.push(format!("{detail}Replaces: Join on {names}"));
                lines.push(format!("{detail}One-Time Filter: false"));
            }
            if let Operator::EmptyScan(alias) = &step.op {
                lines.push(format!(
                    "{detail}Replaces: Scan on {}",
                    quote(alias.clone())
                ));
                lines.push(format!("{detail}One-Time Filter: false"));
            }
            if let Operator::Join {
                algorithm,
                residual,
                unique,
                rejected,
                ..
            } = &step.op
            {
                if *unique {
                    lines.push(format!("{detail}Inner Unique: true"));
                }
                if let Algorithm::Merge(keys) = algorithm {
                    if !keys.is_empty() {
                        lines.push(format!("{detail}Merge Cond: {}", conjunction(keys)));
                    }
                }
                if let Algorithm::Hash(keys) = algorithm {
                    lines.push(format!("{detail}Hash Cond: {}", conjunction(keys)));
                }
                if let Algorithm::NestedLoop {
                    ordered_lookup: Some(condition),
                } = algorithm
                {
                    lines.push(format!("{detail}Ordered Lookup Cond: {condition}"));
                }
                if !residual.is_empty() {
                    lines.push(format!("{detail}Join Filter: {}", conjunction(residual)));
                    if let Some(n) = rejected.filter(|n| *n > 0.0) {
                        lines.push(format!("{detail}Rows Removed by Join Filter: {n:.0}"));
                    }
                }
                let n = step.fallbacks;
                if let Some(label) = algorithm.fallback_label().filter(|_| n > 0) {
                    lines.push(format!("{detail}{label}: {n} (rescan)"));
                }
            }
            if let Operator::MergeOrder { keys, runs } = &step.op {
                lines.push(format!("{detail}Sort Mode: If Needed"));
                lines.push(format!("{detail}Sort Key: {}", keys.join(", ")));
                if let Some((sorted, ordered)) = runs {
                    lines.push(format!(
                        "{detail}Sort Runs: {sorted}  Presorted Runs: {ordered}"
                    ));
                }
            }
            if let Operator::MergeAppend(keys) = &step.op {
                if !keys.is_empty() {
                    lines.push(format!("{detail}Sort Key: {}", keys.join(", ")));
                }
            }
            if let Operator::Sort {
                keys,
                presorted,
                stats,
            } = &step.op
            {
                lines.push(format!("{detail}Sort Key: {}", keys.join(", ")));
                if *presorted > 0 {
                    lines.push(format!(
                        "{detail}Presorted Key: {}",
                        keys[..*presorted].join(", ")
                    ));
                }
                if let Some(stats) = stats {
                    let method = stats.method;
                    let space = stats.space_kb;
                    let storage = if stats.spilled { " (spilled)" } else { "" };
                    lines.push(format!(
                        "{detail}Sort Method: {method}  Memory: {space}kB{storage}"
                    ));
                }
            }
            if let Operator::Aggregate { sets, .. } = &step.op {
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
            }
            if let Operator::Aggregate { groups, .. } | Operator::Group(groups) = &step.op {
                if !groups.is_empty() {
                    lines.push(format!("{detail}Group Key: {}", groups.join(", ")));
                }
            }
            if let Operator::Membership {
                restrictions: predicates,
                ..
            } = &step.op
            {
                if !predicates.is_empty() {
                    lines.push(format!(
                        "{detail}SubPlan Filter: {}",
                        conjunction(predicates)
                    ));
                }
            }
            if step.fallbacks > 0
                && matches!(step.op, Operator::Membership { .. } | Operator::Materialize)
            {
                lines.push(format!(
                    "{detail}SubPlan Build Fallbacks: {} (rescan)",
                    step.fallbacks
                ));
            }
            if !step.filter.is_empty() {
                lines.push(format!("{detail}Filter: {}", conjunction(&step.filter)));
            }
            if let Some(n) = rejected {
                lines.push(format!("{detail}Rows Removed by Filter: {n:.0}"));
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

    pub(in crate::session) fn json(&self) -> Value {
        let steps = &self.steps;
        let mut plans: Vec<Value> = Vec::with_capacity(steps.len());
        for step in steps {
            let mut plan = json!({});
            if matches!(
                step.op,
                Operator::Scan { disabled: true, .. }
                    | Operator::Join { disabled: true, .. }
                    | Operator::Aggregate { disabled: true, .. }
            ) {
                plan["Disabled"] = json!(true);
            }
            if step.fallbacks > 0
                && matches!(step.op, Operator::Membership { .. } | Operator::Materialize)
            {
                plan["SubPlan Build Fallbacks"] = json!(step.fallbacks);
                plan["Fallback Strategy"] = json!("Rescan");
            }
            if let Operator::Memoize { cache: Some(c), .. }
            | Operator::Probe { cache: Some(c), .. } = &step.op
            {
                plan["Cache Hits"] = json!(c.hits);
                plan["Cache Misses"] = json!(c.misses);
                plan["Cache Overflows"] = json!(c.overflows);
            }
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
                    if let Some(counts) = action.tuples {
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
                    if let Some(reads) = action.reads {
                        plan["Shared Read Blocks"] = json!(reads);
                    }
                    if !action.targets.is_empty() {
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
                    for field in &action.details {
                        match field {
                            ActionDetail::Text(key, text) => plan[*key] = json!(text),
                            ActionDetail::Count(key, n) | ActionDetail::Removed(key, n) => {
                                plan[*key] = json!(n)
                            }
                            ActionDetail::Arbiters(names) => {
                                plan["Conflict Arbiter Indexes"] = json!(names)
                            }
                        }
                    }
                }
                Operator::Sample {
                    method,
                    percent,
                    seed,
                } => {
                    plan["Sampling Method"] = json!(method);
                    plan["Sampling Parameters"] = json!([percent]);
                    if let Some(seed) = seed {
                        plan["Repeatable Seed"] = json!(seed);
                    }
                }
                Operator::BitmapCombine { .. } => {}
                Operator::BitmapIndex { name, condition } => {
                    plan["Index Name"] = json!(name);
                    if let Some(condition) = condition {
                        plan["Index Cond"] = json!(condition);
                    }
                }
                Operator::Window {
                    definition,
                    run,
                    pass,
                } => {
                    plan["Window"] = json!(definition);
                    if !run.is_empty() {
                        plan["Run Condition"] = json!(conjunction(run));
                    }
                    if *pass {
                        plan["Pass Through"] = json!(true);
                    }
                }
                Operator::ReplacedAggregate(replaced) => plan["Replaces"] = json!(replaced),
                Operator::Gate(test) => plan["One-Time Filter"] = json!(test),
                Operator::EmptyJoin(names) => {
                    plan["Replaces"] = json!(format!("Join on {names}"));
                    plan["One-Time Filter"] = json!("false");
                }
                Operator::EmptyScan(alias) => {
                    plan["Replaces"] = json!(format!("Scan on {}", quote(alias.clone())));
                    plan["One-Time Filter"] = json!("false");
                }
                Operator::Gather {
                    planned,
                    launched,
                    single,
                    ..
                } => {
                    plan["Workers Planned"] = json!(planned);
                    if let Some(n) = launched {
                        plan["Workers Launched"] = json!(n);
                    }
                    if *single {
                        plan["Single Copy"] = json!(true);
                    }
                }
                Operator::SetOp { command, hashed } => {
                    plan["Command"] = json!(command.command());
                    plan["Strategy"] = json!(if *hashed { "Hashed" } else { "Sorted" });
                }
                Operator::Recursive(union) => {
                    plan["Distinct"] = json!(union.distinct);
                    for (key, value) in &union.traversal {
                        plan[*key] = json!(value);
                    }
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
                    call,
                } => {
                    plan["Function Name"] = json!(name);
                    plan["Alias"] = json!(alias);
                    if let Some(schema) = schema {
                        plan["Schema"] = json!(schema);
                    }
                    if let Some(call) = call {
                        plan["Function Call"] = json!(call);
                    }
                }
                Operator::Probe {
                    strategy,
                    condition,
                    ..
                } => {
                    plan["Strategy"] = json!(strategy);
                    plan["Probe Cond"] = json!(condition);
                }
                Operator::Hash if step.fallbacks > 0 => {
                    plan["Hash Build Fallbacks"] = json!(step.fallbacks);
                }
                Operator::Memoize { keys, mode, .. } => {
                    plan["Cache Key"] = json!(keys.join(", "));
                    plan["Cache Mode"] = json!(mode);
                }
                Operator::Values(alias) | Operator::Subquery(alias) => plan["Alias"] = json!(alias),
                Operator::Append { parallel } => {
                    if *parallel {
                        plan["Parallel Aware"] = json!(true);
                    }
                }
                Operator::MergeOrder { keys, runs } => {
                    plan["Sort Mode"] = json!("If Needed");
                    plan["Sort Key"] = json!(keys);
                    if let Some((sorted, ordered)) = runs {
                        plan["Sort Runs"] = json!(sorted);
                        plan["Presorted Runs"] = json!(ordered);
                    }
                }
                Operator::MergeAppend(keys) => {
                    if !keys.is_empty() {
                        plan["Sort Key"] = json!(keys);
                    }
                }
                Operator::Sort {
                    keys,
                    presorted,
                    stats,
                } => {
                    plan["Sort Key"] = json!(keys);
                    if *presorted > 0 {
                        plan["Presorted Key"] = json!(keys[..*presorted]);
                    }
                    if let Some(stats) = stats {
                        plan["Sort Method"] = json!(stats.method);
                        plan["Sort Space Used"] = json!(stats.space_kb);
                        plan["Sort Space Type"] = json!("Memory");
                        if stats.spilled {
                            plan["Spilled"] = json!(true);
                        }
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
                        if let Some(condition) = &index.condition {
                            plan["Index Cond"] = json!(condition);
                        }
                        plan["Scan Direction"] = json!(if index.backward {
                            "Backward"
                        } else {
                            "Forward"
                        });
                    }
                    if let Some(condition) = index
                        .as_ref()
                        .filter(|idx| idx.bitmap)
                        .and_then(|idx| idx.condition.as_ref())
                    {
                        plan["Recheck Cond"] = json!(condition);
                        if let Some(n) = index.as_ref().and_then(|idx| idx.recheck_removed) {
                            plan["Rows Removed by Index Recheck"] = json!(n);
                        }
                    }
                    plan["Relation Name"] = json!(name);
                    plan["Alias"] = json!(alias);
                    if let Some(schema) = schema {
                        plan["Schema"] = json!(schema);
                    }
                }
                Operator::Join {
                    kind,
                    algorithm,
                    residual,
                    unique,
                    rejected,
                    ..
                } => {
                    if *unique {
                        plan["Inner Unique"] = json!(true);
                    }
                    plan["Join Type"] = json!(kind);
                    if let Algorithm::Merge(keys) = algorithm {
                        if !keys.is_empty() {
                            plan["Merge Cond"] = json!(conjunction(keys));
                        }
                    }
                    if let Algorithm::Hash(keys) = algorithm {
                        plan["Hash Cond"] = json!(conjunction(keys));
                    }
                    if let Algorithm::NestedLoop {
                        ordered_lookup: Some(condition),
                    } = algorithm
                    {
                        plan["Ordered Lookup Cond"] = json!(condition);
                    }
                    if !residual.is_empty() {
                        plan["Join Filter"] = json!(conjunction(residual));
                        if let Some(n) = rejected {
                            plan["Rows Removed by Join Filter"] = json!(n);
                        }
                    }
                    let n = step.fallbacks;
                    if let Some(label) = algorithm.fallback_label().filter(|_| n > 0) {
                        plan[label] = json!(n);
                        plan["Fallback Strategy"] = json!("Rescan");
                    }
                }
                Operator::Membership {
                    restrictions: predicates,
                    ..
                } => {
                    if !predicates.is_empty() {
                        plan["SubPlan Filter"] = json!(conjunction(predicates));
                    }
                }
                Operator::Group(keys) => plan["Group Key"] = json!(keys),
                Operator::Aggregate {
                    phase,
                    strategy,
                    groups,
                    sets,
                    ..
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
                    if !sets.is_empty() {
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
                    if !groups.is_empty() {
                        plan["Group Key"] = json!(groups);
                    }
                }
                Operator::Limit(ties) => {
                    if !ties.is_empty() {
                        plan["With Ties"] = json!(ties);
                    }
                }
                Operator::LockRows {
                    targets,
                    mode,
                    wait,
                    skipped,
                } => {
                    plan["Row Marks"] = json!(targets);
                    plan["Lock Mode"] = json!(mode);
                    plan["Wait Policy"] = json!(wait);
                    if let Some(n) = skipped {
                        plan["Rows Skipped by Lock"] = json!(n);
                    }
                }
                Operator::Result
                | Operator::ProjectSet
                | Operator::Unique
                | Operator::Materialize
                | Operator::Hash => {}
            }
            plan["Node Type"] = Value::from(step.label());
            if !step.output.is_empty() {
                plan["Output"] = json!(step.output);
            }
            if !step.filter.is_empty() {
                plan["Filter"] = json!(conjunction(&step.filter));
            }
            match step.runtime.per_loop() {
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
                        if matches!(step.op, Operator::Modification(_)) && rows.fract() == 0.0 {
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
