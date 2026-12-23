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
use super::{system_view, Oid, QueryRows};
use serde_json::{json, Value};

pub(in crate::session) fn json_columns() -> Vec<crate::SelectColumn> {
    vec![system_view::column(b"QUERY PLAN", Oid::JSON)]
}

pub(super) fn output(
    mut main: Value,
    reads: Option<u64>,
    summary: Option<(f64, Option<f64>)>,
) -> error::Result<QueryRows> {
    if let Some(reads) = reads {
        main["Shared Read Blocks"] = json!(reads);
    }
    rows(&Value::Array(vec![document(main, summary)]).to_string())
}

fn document(plan: Value, summary: Option<(f64, Option<f64>)>) -> Value {
    let mut result = Value::Object(serde_json::Map::from_iter([("Plan".to_owned(), plan)]));
    if let Some((planning, execution)) = summary {
        result["Planning Time"] = json!(planning);
        if let Some(execution) = execution {
            result["Execution Time"] = json!(execution);
        }
    }
    result
}

pub(super) fn documents(plans: &[super::StatementPlan]) -> error::Result<QueryRows> {
    let documents = plans.iter().map(|statement| {
        document(statement.plan.json(), statement.summary.as_ref().map(super::Summary::times))
    });
    rows(&Value::Array(documents.collect()).to_string())
}

pub(in crate::session) fn rows(text: &str) -> error::Result<QueryRows> {
    let result = values::ScalarValue::from_bytes(&Oid::JSON.sql_type(), text.as_bytes())
        .map_err(|_| sql_error::invalid_row())?;
    Ok((json_columns(), vec![vec![result]]))
}

// The inline-input wire format orders fields and keeps scalar arrays on
// one line. The physical tree has already supplied all values and roles.
pub(super) fn inline(mut plan: Value) -> error::Result<QueryRows> {
    fn fields(node: &Value, indent: &str) -> String {
        const ORDER: &[&str] = &[
            "Node Type",
            "Operation",
            "Parent Relationship",
            "Parallel Aware",
            "Async Capable",
            "Schema",
            "Relation Name",
            "Alias",
            "Disabled",
            "Target Tables",
            "Actual Startup Time",
            "Actual Total Time",
            "Actual Rows",
            "Actual Loops",
            "Shared Read Blocks",
            "Output",
            "Rule Condition",
            "Rows Matching Rule",
            "Filter",
            "Rows Removed by Filter",
            "Conflict Resolution",
            "Conflict Arbiter Indexes",
            "Conflict Filter",
            "Rows Removed by Conflict Filter",
            "Tuples Inserted",
            "Conflicting Tuples",
        ];
        let mut fields: Vec<_> = node.as_object().expect("plan object").iter().collect();
        fields.sort_by_key(|(key, _)| {
            ORDER
                .iter()
                .position(|name| name == key)
                .unwrap_or(ORDER.len())
        });
        fields
            .into_iter()
            .map(|(key, value)| {
                let text = match value {
                    Value::Array(items) => {
                        let items = items.iter().map(Value::to_string).collect::<Vec<_>>();
                        format!("[{}]", items.join(", "))
                    }
                    _ => value.to_string(),
                };
                format!(r#"{indent}"{key}": {text}"#)
            })
            .collect::<Vec<_>>()
            .join(",\n")
    }

    let inputs = plan
        .as_object_mut()
        .expect("plan object")
        .remove("Plans")
        .expect("inline input");
    rows(&format!(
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
        fields(&plan, "      "),
        fields(&inputs[0], "          ")
    ))
}
