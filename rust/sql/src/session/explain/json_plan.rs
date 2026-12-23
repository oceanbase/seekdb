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
    formatted: bool,
) -> error::Result<QueryRows> {
    if let Some(reads) = reads {
        main["Shared Read Blocks"] = json!(reads);
    }
    render(Value::Array(vec![document(main, summary)]), formatted)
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
        document(
            statement.plan.json(),
            statement.summary.as_ref().map(super::Summary::times),
        )
    });
    render(
        Value::Array(documents.collect()),
        plans.iter().any(|p| p.plan.has_table_function()),
    )
}

// PG displays object groups over multiple lines, but scalar lists such
// as Output on a single line. Keep the existing compact format for
// operators that have not yet switched to PostgreSQL's grouped output.
fn render(document: Value, formatted: bool) -> error::Result<QueryRows> {
    if !formatted {
        return rows(&document.to_string());
    }
    let mut output = String::new();
    write_group(&document, 0, &mut output);
    rows(&output)
}

fn write_group(group: &Value, level: usize, out: &mut String) {
    let indent = |out: &mut String, n: usize| {
        out.push('\n');
        out.extend(std::iter::repeat_n(' ', 2 * n));
    };
    match group {
        Value::Object(map) if !map.is_empty() => {
            // serde_json stores objects by key. Restore the order in which
            // ExplainNode emits identification, properties and children.
            const KEYS: &[&str] = &[
                "Plan",
                "Node Type",
                "Parent Relationship",
                "Parallel Aware",
                "Async Capable",
                "Schema",
                "Relation Name",
                "Function Name",
                "Table Function Name",
                "Alias",
                "Disabled",
                "Output",
            ];
            let mut items = map.iter().collect::<Vec<_>>();
            items.sort_by_key(|(k, _)| {
                KEYS.iter()
                    .position(|name| name == k)
                    .unwrap_or_else(|| KEYS.len() + usize::from(*k == "Plans"))
            });
            out.push('{');
            for (i, (key, value)) in items.into_iter().enumerate() {
                if i > 0 {
                    out.push(',')
                }
                indent(out, level + 1);
                out.push_str(&json!(key).to_string());
                out.push_str(": ");
                write_group(value, level + 1, out);
            }
            indent(out, level);
            out.push('}');
        }
        Value::Array(items) => {
            let grouped = items.iter().any(Value::is_object);
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                    if !grouped {
                        out.push(' ');
                    }
                }
                if grouped {
                    indent(out, level + 1);
                }
                write_group(item, level + 1, out);
            }
            if grouped {
                indent(out, level);
            }
            out.push(']');
        }
        _ => out.push_str(&group.to_string()),
    }
}

pub(in crate::session) fn rows(text: &str) -> error::Result<QueryRows> {
    let result = values::ScalarValue::from_bytes(&Oid::JSON.sql_type(), text.as_bytes())
        .map_err(|_| sql_error::invalid_row())?;
    Ok((json_columns(), vec![vec![result]]))
}
