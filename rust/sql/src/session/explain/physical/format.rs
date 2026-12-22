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

use super::{Description, Id, Operator, Runtime, Step};
use serde_json::{json, Value};
use sql_types::postgres::identifier::quote;

impl Step<'_> {
    fn label(&self) -> &'static str {
        match self.op {
            Operator::Result => "Result",
            Operator::Scan(..) => "Seq Scan",
            Operator::Limit => "Limit",
            Operator::Aggregate { .. } => "Aggregate",
            Operator::Join { .. } => "Hash Join",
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

impl Description<'_> {
    pub(in crate::session::explain) fn text(&self) -> Vec<String> {
        let mut todo = vec![(Id(self.steps.len() - 1), 0)];
        let mut lines = Vec::new();
        while let Some((id, depth)) = todo.pop() {
            let step = &self.steps[id.0];
            let mut line = if depth == 0 {
                String::new()
            } else {
                format!("{}->  ", " ".repeat(depth * 6 - 4))
            };
            match &step.op {
                Operator::Scan(table, schema) => {
                    line.push_str("Seq Scan on ");
                    if self.verbose {
                        line.push_str(&quote((*schema).to_owned()));
                        line.push('.');
                    }
                    line.push_str(&quote(table.name.clone()));
                    if table.name != table.alias {
                        line.push(' ');
                        line.push_str(&quote(table.alias.clone()));
                    }
                }
                Operator::Join { kind, .. } if *kind != "Inner" => {
                    line.push_str(&format!("Hash {kind} Join"))
                }
                Operator::Aggregate { hashed: true, .. } => line.push_str("HashAggregate"),
                Operator::Aggregate { groups, .. } if !groups.is_empty() => {
                    line.push_str("GroupAggregate")
                }
                _ => line.push_str(step.label()),
            }
            let mut rejected = None;
            match step.runtime {
                Runtime::NeverExecuted => line.push_str(" (never executed)"),
                Runtime::Measured {
                    rows,
                    loops,
                    removed,
                } => {
                    line.push_str(&format!(" (actual rows={rows:.2} loops={loops})"));
                    rejected = removed.filter(|n| *n > 0.0);
                }
                Runtime::NotRequested | Runtime::Unavailable => {}
            }
            lines.push(line);
            let detail = " ".repeat(depth * 6 + 2);
            if !step.output.is_empty() {
                lines.push(format!("{detail}Output: {}", step.output.join(", ")));
            }
            if let Operator::Join {
                keys,
                residual,
                unique,
                ..
            } = &step.op
            {
                if *unique {
                    lines.push(format!("{detail}Inner Unique: true"));
                }
                lines.push(format!("{detail}Hash Cond: {}", conjunction(keys)));
                if !residual.is_empty() {
                    lines.push(format!("{detail}Join Filter: {}", conjunction(residual)));
                }
                let n = step.fallbacks;
                if n > 0 {
                    lines.push(format!("{detail}Hash Build Fallbacks: {n} (rescan)"));
                }
            }
            if let Operator::Aggregate { groups, .. } = &step.op {
                if !groups.is_empty() {
                    lines.push(format!("{detail}Group Key: {}", groups.join(", ")));
                }
            }
            if !step.filter.is_empty() {
                lines.push(format!("{detail}Filter: {}", conjunction(&step.filter)));
            }
            if let Some(n) = rejected {
                lines.push(format!("{detail}Rows Removed by Filter: {n:.0}"));
            }
            todo.extend(step.children.iter().rev().map(|&child| (child, depth + 1)));
        }
        lines
    }

    pub(in crate::session::explain) fn json(&self) -> Value {
        let mut plans: Vec<Value> = Vec::with_capacity(self.steps.len());
        for step in &self.steps {
            let mut plan = json!({"Node Type":step.label()});
            match &step.op {
                Operator::Scan(table, schema) => {
                    plan["Relation Name"] = json!(table.name);
                    plan["Alias"] = json!(table.alias);
                    if self.verbose {
                        plan["Schema"] = json!(schema);
                    }
                }
                Operator::Join {
                    kind,
                    keys,
                    residual,
                    unique,
                } => {
                    if *unique {
                        plan["Inner Unique"] = json!(true);
                    }
                    plan["Join Type"] = json!(kind);
                    plan["Hash Cond"] = json!(conjunction(keys));
                    if !residual.is_empty() {
                        plan["Join Filter"] = json!(conjunction(residual));
                    }
                    let n = step.fallbacks;
                    if n > 0 {
                        plan["Hash Build Fallbacks"] = json!(n);
                        plan["Fallback Strategy"] = json!("Rescan");
                    }
                }
                Operator::Aggregate { hashed, groups } => {
                    plan["Strategy"] = json!(if *hashed {
                        "Hashed"
                    } else if groups.is_empty() {
                        "Plain"
                    } else {
                        "Sorted"
                    });
                    if !groups.is_empty() {
                        plan["Group Key"] = json!(groups);
                    }
                }
                Operator::Result | Operator::Limit | Operator::Hash => {}
            }
            if !step.output.is_empty() {
                plan["Output"] = json!(step.output);
            }
            if !step.filter.is_empty() {
                plan["Filter"] = json!(conjunction(&step.filter));
            }
            match step.runtime {
                Runtime::Measured {
                    rows,
                    loops,
                    removed,
                } => {
                    plan["Actual Rows"] = json!(rows);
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
                plan["Plans"] = Value::Array(
                    step.children
                        .iter()
                        .enumerate()
                        .map(|(i, id)| {
                            let mut child = plans[id.0].take();
                            child["Parent Relationship"] =
                                json!(if i == 0 { "Outer" } else { "Inner" });
                            child
                        })
                        .collect(),
                );
            }
            plans.push(plan);
        }
        plans.pop().expect("a description has a root")
    }
}
