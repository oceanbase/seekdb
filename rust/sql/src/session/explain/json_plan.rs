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

pub(in crate::session) fn output(main: Value, reads: Option<u64>) -> error::Result<QueryRows> {
    analyzed(main, reads, None)
}

pub(super) fn analyzed(
    mut main: Value,
    reads: Option<u64>,
    summary: Option<[f64; 2]>,
) -> error::Result<QueryRows> {
    if let Some(reads) = reads {
        main["Shared Read Blocks"] = json!(reads);
    }
    let mut result = document(main);
    if let Some([planning, execution]) = summary {
        result["Planning Time"] = json!(planning);
        result["Execution Time"] = json!(execution);
    }
    rows(&Value::Array(vec![result]).to_string())
}

// Wrap the existing tree without serializing its children again.
fn document(plan: Value) -> Value {
    Value::Object(serde_json::Map::from_iter([("Plan".to_owned(), plan)]))
}

pub(super) fn documents(plans: impl Iterator<Item = Value>) -> error::Result<QueryRows> {
    rows(&Value::Array(plans.map(document).collect()).to_string())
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
