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

//! PostgreSQL EXPLAIN YAML, returned as one multiline text value.
use super::{columns, system_view, QueryRows};
use serde_json::Value;
use std::fmt::Write;

pub(super) fn rows(document: &Value) -> error::Result<QueryRows> {
    let plans = document.as_array().ok_or_else(sql_error::invalid_row)?;
    let mut output = String::new();
    if plans.is_empty() {
        output.push_str("[]");
    }
    // Keep traversal off the call stack, including for deeply nested Plans.
    let mut pending: Vec<_> = plans.iter().rev().map(|plan| (0, None, plan)).collect();
    let mut inline = false;
    while let Some((indent, label, value)) = pending.pop() {
        if inline {
            output.push(' ');
        } else if !output.is_empty() {
            output.push('\n');
            output.extend(std::iter::repeat_n(' ', indent));
        }
        inline = false;
        if let Some(key) = label {
            // Labels are plan properties or names from the planner settings allowlist.
            output.push_str(key);
            output.push(':');
        } else {
            output.push('-');
        }
        match value {
            Value::Object(fields) if !fields.is_empty() => {
                // The first property of an unlabeled group follows its dash.
                inline = label.is_none();
                let start = pending.len();
                pending.extend(
                    fields
                        .iter()
                        .map(|(key, child)| (indent + 2, Some(key.as_str()), child)),
                );
                let children = &mut pending[start..];
                children.sort_by_key(|(_, key, _)| field_order(*key));
                children.reverse();
            }
            Value::Array(items) if label.is_none() && items.iter().all(Value::is_string) => {
                // ExplainPropertyListNested uses flow style for grouping sets.
                output.push_str(" [");
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        output.push_str(", ");
                    }
                    write_scalar(&mut output, item);
                }
                output.push(']');
            }
            Value::Array(items) if !items.is_empty() => {
                pending.extend(items.iter().rev().map(|item| (indent + 2, None, item)));
            }
            Value::Number(time) if matches!(label, Some(key) if key.ends_with("I/O Read Time") || key.ends_with("I/O Write Time")) => {
                let ms = time.as_f64().ok_or_else(sql_error::invalid_row)?;
                write!(output, " {ms:.3}").expect("writing to a String cannot fail");
            }
            // Spell out empty collections so a YAML reader does not see null.
            scalar => {
                output.push(' ');
                write_scalar(&mut output, scalar);
            }
        }
    }
    Ok((columns(), vec![vec![system_view::text(output)]]))
}

fn write_scalar(output: &mut String, value: &Value) {
    // Like PostgreSQL's escape_yaml, start with JSON quoting. Escape the
    // remaining YAML control characters and Unicode line breaks as well.
    for character in value.to_string().chars() {
        match character {
            '\u{7f}'..='\u{9f}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{feff}'
            | '\u{fffe}'
            | '\u{ffff}' => {
                write!(output, "\\u{:04x}", character as u32)
                    .expect("writing to a String cannot fail");
            }
            _ => output.push(character),
        }
    }
}

// serde_json sorts keys alphabetically. Keep the plan header first and
// subplans after the details of their parent, as in PostgreSQL.
fn field_order(key: Option<&str>) -> u8 {
    match key {
        Some("Plan" | "Node Type") => 0,
        Some("Strategy" | "Operation" | "Settings") => 1,
        Some("Partial Mode" | "Query Identifier") => 2,
        Some("Parent Relationship") => 3,
        Some("Subplan Name") => 4,
        Some("Parallel Aware") => 5,
        Some("Async Capable") => 6,
        Some("Relation Name" | "Function Name" | "CTE Name") => 7,
        Some("Schema") => 8,
        Some("Alias") => 9,
        Some("Startup Cost") => 10,
        Some("Total Cost") => 11,
        Some("Plan Rows") => 12,
        Some("Plan Width") => 13,
        Some("Actual Startup Time") => 14,
        Some("Actual Total Time") => 15,
        Some("Actual Rows") => 16,
        Some("Actual Loops") => 17,
        Some("Disabled") => 18,
        Some("Output") => 19,
        Some("Time" | "Average Prefetch Distance") => 21,
        Some("Output Volume" | "Max Prefetch Distance") => 22,
        Some("Format" | "Prefetch Capacity") => 23,
        Some("I/O Count") => 24,
        Some("I/O Waits") => 25,
        Some("Average I/O Size") => 26,
        Some("Average I/Os In Progress") => 27,
        Some("Shared Read Blocks") => 28,
        Some("Shared I/O Read Time") => 29,
        Some("Shared I/O Write Time") => 30,
        Some("Local I/O Read Time") => 31,
        Some("Local I/O Write Time") => 32,
        Some("Temp I/O Read Time") => 33,
        Some("Temp I/O Write Time") => 34,
        Some("Plans" | "Execution Time") => 35,
        _ => 20,
    }
}
