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

//! JSON for INSERT with a literal input. Keep the server's field order and
//! inline scalar arrays; JSON escaping is handled by serde_json.
use super::{
    conflict, Access, ModifyTarget, Parameters, QueryRows, TriggerEvent, WriteKind, WritePlan,
};
use error::Result;
use serde_json::{json, Value};

struct PlanNode {
    properties: Vec<(&'static str, Value)>,
}

impl PlanNode {
    fn new(kind: &str, role: &'static str, value: &str) -> Self {
        Self {
            properties: vec![
                ("Node Type", json!(kind)),
                (role, json!(value)),
                ("Parallel Aware", json!(false)),
                ("Async Capable", json!(false)),
            ],
        }
    }

    fn add(&mut self, name: &'static str, value: impl Into<Value>) {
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

pub(in crate::session::explain) fn insert_json(
    access: &Access<'_>,
    mut query: crate::QuerySource<'_>,
    types: Parameters<'_>,
) -> Result<QueryRows> {
    query.settings.explain_write = true;
    let plan = WritePlan::compile(
        access,
        crate::WriteSource {
            node: query.node,
            settings: query.settings,
            source: query.source,
        },
        types,
    )?;
    let ModifyTarget::Table(id) = &plan.target.table else {
        return Err(sql_error::unsupported());
    };
    let table = access.resolve(id)?;
    let resolver = access.resolver()?;
    let terms = plan
        .target
        .terms
        .as_deref()
        .ok_or_else(sql_error::invalid_row)?;
    if !matches!(plan.target.kind, WriteKind::Insert)
        || plan.source.is_some()
        || plan.conflict_exists().is_some()
        || !plan.returning_subplans().is_empty()
        || resolver
            .table_update_rule(table.oid(), TriggerEvent::Insert)?
            .is_some()
    {
        return Err(sql_error::unsupported());
    }
    let alias = query
        .node
        .insert_target_alias()
        .unwrap_or(table.name.as_bytes());
    let mut root = PlanNode::new("ModifyTable", "Operation", "Insert");
    root.add("Relation Name", table.name.as_str());
    root.add("Alias", std::str::from_utf8(alias)?);
    root.add("Disabled", false);
    if let Some(info) = conflict(resolver, query.node, &plan, &table)? {
        root.add("Conflict Resolution", info.action);
        if !info.arbiters.is_empty() {
            root.add("Conflict Arbiter Indexes", info.arbiters);
        }
        if let Some(filter) = info.filter {
            root.add("Conflict Filter", filter);
        }
    }
    let multiple = terms.input_rows > 1;
    let kind = if multiple { "Values Scan" } else { "Result" };
    let mut input = PlanNode::new(kind, "Parent Relationship", "Outer");
    if multiple {
        input.add("Alias", "*VALUES*");
    }
    input.add("Disabled", false);
    let plan = format!(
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
        root.fields("      "),
        input.fields("          ")
    );
    super::super::json_plan::rows(&plan)
}
