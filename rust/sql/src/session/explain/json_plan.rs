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

//! PostgreSQL JSON plans, derived from the same physical tree as execution.
use super::{system_view, Access, Oid, QueryRows};
use crate::{
    rows::DeferredChecks,
    session::{functions, parallel::Mode, ReadPlan, Session},
};
use executor::{ExecContext, PlanMetrics};
use serde_json::{json, Value};
use std::num::NonZeroUsize;
use values::ScalarValue;

pub(in crate::session) struct Analysis<'a> {
    pub session: &'a Session,
    pub control: ExecContext<'a>,
    pub pending: &'a mut DeferredChecks,
    pub values: &'a [ScalarValue],
    pub buffers: bool,
    pub reads: u64,
}

impl Analysis<'_> {
    pub(super) fn run(
        &mut self,
        access: &Access<'_>,
        plan: &ReadPlan,
        metrics: &PlanMetrics,
        materialize: bool,
        mode: Mode,
    ) -> error::Result<(Vec<Vec<ScalarValue>>, Option<(usize, u64)>)> {
        let checks = Default::default();
        let functions = functions::Calls::new(self.session, access).with_checks(&checks);
        let mut rows = Vec::new();
        let mut retained = 0;
        let control = self.control.with_metrics(metrics);
        let mut delivered = 0;
        if let Mode::SingleCopy { invisible } = mode {
            if let Some((batch, reads)) =
                self.session
                    .gather(access, plan, self.values, control, invisible)?
            {
                self.reads += reads;
                delivered = batch.len() as u64;
                if materialize {
                    control.account_rows(&mut retained, &batch)?;
                    rows = batch;
                }
                return Ok((rows, Some((1, delivered))));
            }
        }
        let _leader = (mode != Mode::Serial).then(|| self.session.parallel_leader());
        let start = engine::thread_block_reads();
        functions.evaluate(|eval| {
            plan.execute(self.values, access, control, eval, |mut batches| {
                while let Some(batch) = batches.next_batch(NonZeroUsize::new(64).unwrap())? {
                    delivered += batch.len() as u64;
                    if materialize {
                        control.account_rows(&mut retained, &batch)?;
                        rows.extend(batch);
                    }
                }
                Ok(())
            })
        })?;
        self.reads += engine::thread_block_reads().wrapping_sub(start);
        self.pending.append(checks.into_inner());
        Ok((
            rows,
            matches!(mode, Mode::SingleCopy { .. }).then_some((0, delivered)),
        ))
    }
}

pub(in crate::session) fn json_columns() -> Vec<crate::SelectColumn> {
    vec![system_view::column(b"QUERY PLAN", Oid::JSON)]
}

pub(in crate::session) fn output(mut main: Value, reads: Option<u64>) -> error::Result<QueryRows> {
    if let Some(reads) = reads {
        main["Shared Read Blocks"] = json!(reads);
    }
    documents(std::iter::once(main))
}

// json! converts interpolated Values through Serialize, which would
// rebuild the entire subtree just to wrap it in a single "Plan" field.
pub(super) fn documents(plans: impl Iterator<Item = Value>) -> error::Result<QueryRows> {
    let documents = plans
        .map(|plan| Value::Object(serde_json::Map::from_iter([("Plan".to_owned(), plan)])))
        .collect();
    rows(&Value::Array(documents).to_string())
}

pub(in crate::session) fn rows(text: &str) -> error::Result<QueryRows> {
    let result = values::ScalarValue::from_bytes(&Oid::JSON.sql_type(), text.as_bytes())
        .map_err(|_| sql_error::invalid_row())?;
    Ok((json_columns(), vec![vec![result]]))
}

// Keep field insertion order until serialization. Inline nodes can be
// indented without reparsing an already serialized JSON document.
pub(super) struct PlanNode {
    children: Vec<Child>,
    properties: Vec<(&'static str, Value)>,
}

enum Child {
    Inline(PlanNode),
    Object(Value),
}

impl PlanNode {
    pub(super) fn new(kind: &str, role: &'static str, value: &str) -> Self {
        Self {
            children: vec![],
            properties: vec![
                ("Node Type", json!(kind)),
                (role, json!(value)),
                ("Parallel Aware", json!(false)),
                ("Async Capable", json!(false)),
            ],
        }
    }

    pub(super) fn child(&mut self, value: Value) {
        self.children.push(Child::Object(value));
    }

    pub(super) fn inline(&mut self, node: Self) {
        self.children.push(Child::Inline(node));
    }

    pub(super) fn object(self) -> Value {
        let mut object: Value = Value::Object(
            self.properties
                .into_iter()
                .map(|(k, v)| (k.to_owned(), v))
                .collect(),
        );
        if !self.children.is_empty() {
            object["Plans"] = Value::Array(
                self.children
                    .into_iter()
                    .map(|child| match child {
                        Child::Object(value) => value,
                        Child::Inline(plan) => plan.object(),
                    })
                    .collect(),
            );
        }
        object
    }

    pub(super) fn rows(self) -> error::Result<QueryRows> {
        // The one-inline-input protocol output uses ordered, indented
        // fields with scalar arrays on one line.
        if let [Child::Inline(input)] = self.children.as_slice() {
            if input.children.is_empty() {
                return rows(&format!(
                    r#"[
  {{
    "Plan": {{
{},
      "Plans": [
        {{
{}
        }}
      ]
    }}
  }}
]"#,
                    self.fields("      "),
                    input.fields("          ")
                ));
            }
        }
        output(self.object(), None)
    }

    pub(super) fn add(&mut self, name: &'static str, value: impl Into<Value>) {
        self.properties.push((name, value.into()));
    }

    fn fields(&self, indent: &str) -> String {
        self.properties
            .iter()
            .map(|(key, value)| {
                let text = match value {
                    Value::Array(names) => {
                        let names = names.iter().map(Value::to_string).collect::<Vec<_>>();
                        format!("[{}]", names.join(", "))
                    }
                    _ => value.to_string(),
                };
                format!(r#"{indent}"{key}": {text}"#)
            })
            .collect::<Vec<_>>()
            .join(",\n")
    }
}
