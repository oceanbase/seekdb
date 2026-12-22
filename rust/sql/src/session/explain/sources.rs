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

use executor::plan::{Inner, PhysicalNode};
use query::{Expr, Function, Query, RangeTableEntry as Source};
use sql_types::postgres::identifier::quote;

enum Scan {
    Result,
    Function(String, String),
    Values,
}

struct Input {
    scan: Scan,
    output: Vec<String>,
}

pub(super) struct Plan {
    inputs: Vec<Input>,
    output: Vec<String>,
    verbose: bool,
}

fn projection(
    resolver: catalog::Resolver<'_, '_>,
    query: &Query<'_>,
    names: &[Vec<String>],
) -> Option<Vec<String>> {
    query
        .projection
        .iter()
        .map(|item| resolver.plan_expression(&item.expression, names).ok())
        .collect()
}

fn simple(query: &Query<'_>) -> bool {
    query.set.is_none()
        && query.filter.is_empty()
        && query.grouping.is_none()
        && query.having.is_empty()
        && query.order.is_empty()
        && !query.options.distinct
        && query.subqueries.is_empty()
        && query.common_tables.is_empty()
        && !query.projection.iter().any(|p| {
            p.expression.contains_set_returning_call()
                || p.expression.contains_window()
                || p.expression.contains_aggregate()
        })
}

pub(super) fn describe(
    resolver: catalog::Resolver<'_, '_>,
    query: &Query<'_>,
    verbose: bool,
) -> Option<Plan> {
    if !simple(query) || query.relations.is_empty() || query.relations.len() > 2 {
        return None;
    }
    let join = query.relations.len() > 1;
    let mut names = Vec::new();
    let mut inputs = Vec::new();
    for source in &query.relations {
        let (scan, output, fields) = match source {
            Source::Derived { query: sub, .. } if simple(sub) && sub.relations.is_empty() => {
                let output = projection(resolver, sub, &names)?;
                let fields = output.iter().map(|s| format!("({s})")).collect();
                (Scan::Result, output, fields)
            }
            Source::Generator {
                argument,
                alias,
                ordinality: false,
                function_source: true,
                ..
            } => {
                let Expr::Call {
                    function: Function::Sql { oid, .. },
                    return_type,
                    ..
                } = argument
                else {
                    return None;
                };
                if return_type.is_composite() || return_type.oid() == catalog::Oid::RECORD {
                    return None;
                }
                let name = resolver.function_scan_name(*oid, verbose).ok()?;
                let alias = quote(String::from_utf8(alias.to_vec()).ok()?);
                let call = resolver.plan_expression(argument, &names).ok()?;
                let output = vec![if join {
                    format!("{alias}.{alias}")
                } else {
                    alias.clone()
                }];
                (
                    Scan::Function(format!("{name} {alias}"), call),
                    output.clone(),
                    output,
                )
            }
            Source::Derived { query: sub, .. }
                if sub.options.values_list && sub.order.is_empty()
                    && sub.limit.is_none() =>
            {
                let columns: Vec<_> = (1..=sub.projection.len())
                    .map(|i| format!(r#""*VALUES*".column{i}"#))
                    .collect();
                (Scan::Values, columns.clone(), columns)
            }
            _ => return None,
        };
        inputs.push(Input { scan, output });
        names.push(fields);
    }
    let output = projection(resolver, query, &names)?;
    Some(Plan {
        inputs,
        output,
        verbose,
    })
}

impl Plan {
    pub(super) fn render<T, I>(&self, root: &PhysicalNode<T, I>) -> Option<Vec<String>> {
        let mut lines = vec![];
        let show = |lines: &mut Vec<String>, prefix: &str, output: &[String]| {
            if self.verbose {
                lines.push(format!("{prefix}  Output: {}", output.join(", ")));
            }
        };
        let mut scan = |input: &Input, node: &PhysicalNode<T, I>, child: bool| -> Option<()> {
            let (start, indent) = if child {
                ("  ->  ", "      ")
            } else {
                ("", "")
            };
            let node = unproject(node);
            let text = match (&input.scan, node) {
                (Scan::Result, PhysicalNode::OneRow) => "Result".to_owned(),
                (Scan::Values, PhysicalNode::Append { .. }) => {
                    r#"Values Scan on "*VALUES*""#.to_owned()
                }
                (Scan::Function(label, _), PhysicalNode::FunctionScan { .. }) => {
                    format!("Function Scan on {label}")
                }
                _ => return None,
            };
            lines.push(format!("{start}{text}"));
            show(
                &mut lines,
                indent,
                if child { &input.output } else { &self.output },
            );
            if self.verbose {
                if let Scan::Function(_, call) = &input.scan {
                    lines.push(format!("{indent}  Function Call: {call}"));
                }
            }
            Some(())
        };
        match (self.inputs.as_slice(), unproject(root)) {
            ([source], _) => scan(source, root, false)?,
            (
                [left, right],
                PhysicalNode::NestedLoop {
                    outer,
                    inner: Inner::Query(inner),
                    probe: None,
                    ..
                },
            ) => {
                scan(left, outer, true)?;
                scan(right, &inner.root, true)?;
                let mut parent = vec!["Nested Loop".to_string()];
                show(&mut parent, "", &self.output);
                parent.append(&mut lines);
                return Some(parent);
            }
            _ => return None,
        }
        Some(lines)
    }
}

fn unproject<T, I>(mut node: &PhysicalNode<T, I>) -> &PhysicalNode<T, I> {
    while let PhysicalNode::Projection { input, .. } | PhysicalNode::BindOuter { input } = node {
        node = input;
    }
    node
}
