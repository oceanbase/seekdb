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
    encode(output.options.output, &Value::Array(vec![document(output, main, summary, settings, memory)]))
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
    if options.buffers && engine::io_timing_enabled() {
        summary.map(|s| s.planning_reads).unwrap_or_default().json(&mut result["Planning"]);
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
    let text = documents.to_string();
    let result = values::ScalarValue::from_bytes(&Oid::JSON.sql_type(), text.as_bytes())
        .map_err(|_| sql_error::invalid_row())?;
    Ok((json_columns(), vec![vec![result]]))
}
