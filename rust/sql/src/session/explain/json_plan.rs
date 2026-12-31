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

//! Structured PostgreSQL plans, derived from the same physical tree as execution.
use super::{system_view, Oid, PgExplainOutput, PlanOutput, QueryRows, Summary};
use serde_json::{json, Value};

pub(in crate::session) fn json_columns() -> Vec<crate::SelectColumn> {
    vec![system_view::column(b"QUERY PLAN", Oid::JSON)]
}

pub(super) fn output(
    output: PlanOutput,
    main: Value,
    summary: Option<&Summary>,
    settings: Option<&[(&str, String)]>,
    memory: Option<(usize, usize)>,
) -> error::Result<QueryRows> {
    let options = output.options;
    let documents = Value::Array(vec![document(output, main, summary, settings, memory)]);
    // Only an explicit COSTS ON selects PostgreSQL's property order here.
    // Compact JSON and JSON with SERIALIZE keep their sorted keys.
    if options.output == PgExplainOutput::Json && options.costs && options.serialize.is_none() {
        let mut text = String::new();
        write_ordered(&mut text, &documents);
        return rows(&text);
    }
    encode(options.output, &documents)
}

fn write_ordered(output: &mut String, value: &Value) {
    match value {
        Value::Object(fields) => {
            let mut fields: Vec<_> = fields.iter().collect();
            fields.sort_by_key(|(key, _)| super::yaml::field_order(Some(key)));
            output.push('{');
            for (index, (key, child)) in fields.into_iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                output.push_str(&json!(key).to_string());
                output.push(':');
                write_ordered(output, child);
            }
            output.push('}');
        }
        Value::Array(items) => {
            output.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    output.push(',');
                }
                write_ordered(output, item);
            }
            output.push(']');
        }
        scalar => output.push_str(&scalar.to_string()),
    }
}

fn document(
    output: PlanOutput,
    plan: Value,
    summary: Option<&Summary>,
    settings: Option<&[(&str, String)]>,
    memory: Option<(usize, usize)>,
) -> Value {
    let options = output.options;
    let mut result = Value::Object(serde_json::Map::from_iter([("Plan".to_owned(), plan)]));
    if let Some(settings) = settings {
        result["Settings"] = Value::Object(settings.iter()
            .map(|(key, value)| (key.to_string(), Value::String(value.clone()))).collect());
    }
    if let Some(query_id) = output.query_id {
        result["Query Identifier"] = json!(query_id);
    }
    if let Some((used, allocated)) = memory {
        result["Planning"] = json!({"Memory Used": used, "Memory Allocated": allocated});
    }
    if let Some(summary) = summary.filter(|_| options.buffers) {
        summary.planning_reads.json(&mut result["Planning"]);
    }
    if let Some(report) = super::serialization::Report::new(options, summary) {
        result["Serialization"] = report.json();
    }
    if let Some((planning, execution)) = summary.filter(|_| options.summary).map(Summary::times) {
        result["Planning Time"] = json!(planning);
        if let Some(execution) = execution {
            result["Execution Time"] = json!(execution);
        }
    }
    result
}

pub(in crate::session) fn encode(format: PgExplainOutput, documents: &Value) -> error::Result<QueryRows> {
    match format {
        PgExplainOutput::Yaml => return super::yaml::rows(documents),
        PgExplainOutput::Text => return Err(sql_error::invalid_row()),
        PgExplainOutput::Json => {}
    }
    rows(&documents.to_string())
}

fn rows(text: &str) -> error::Result<QueryRows> {
    let result = values::ScalarValue::from_bytes(&Oid::JSON.sql_type(), text.as_bytes())
        .map_err(|_| sql_error::invalid_row())?;
    Ok((json_columns(), vec![vec![result]]))
}
