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

//! The binder owns the range names, while ScalarApply owns the actual
//! subplans. Keep only the labels needed to describe those physical nodes.

use super::super::relational::Node;
use super::{Tree, ident, quote};
use catalog::Resolver;
use executor::plan::ProbeKind;
use query::{Expr, Function, Query, RangeTableEntry};

pub(in crate::session) enum ReturningSubplan {
    Result(String),
    FunctionAggregate {
        function: String,
        alias: String,
        columns: String,
        call: String,
        aggregate: String,
    },
}

impl ReturningSubplan {
    pub(in crate::session) fn capture(resolver: Resolver<'_, '_>, query: &Query<'_>) -> Option<Vec<Self>> {
        let mut aliases = std::collections::BTreeSet::new();
        let mut result = Vec::new();
        for child in &query.subqueries {
            let [target] = child.projection.as_slice() else { return None };
            if child.relations.is_empty() && child.filter.is_empty() && child.set.is_none() && child.limit.is_none() {
                result.push(Self::Result(resolver.plan_term(Some(query), child, &target.expression, true).ok()?));
                continue;
            }
            let [RangeTableEntry::Generator { argument, alias, columns, ordinality: false, .. }] =
                child.relations.as_slice() else { return None };
            if !target.expression.contains_aggregate() || !child.filter.is_empty() || !child.having.is_empty() {
                return None;
            }
            let Expr::Call { function, .. } = argument else { return None };
            let oid = match function {
                Function::Procedure(proc) => proc.oid,
                Function::Sql { oid, .. } => *oid,
                _ => return None,
            };
            let name = std::str::from_utf8(alias).ok()?;
            let mut unique = name.to_owned();
            let mut suffix = 0;
            while !aliases.insert(unique.clone()) {
                suffix += 1;
                unique = format!("{name}_{suffix}");
            }
            let alias = quote(unique);
            let columns = columns.iter().map(|column| Some(format!("{alias}.{}", ident(column).ok()?)))
                .collect::<Option<Vec<_>>>()?.join(", ");
            result.push(Self::FunctionAggregate {
                function: resolver.qualified_function_label(oid).ok()?,
                call: resolver.plan_term(Some(query), child, argument, true).ok()?,
                aggregate: resolver.scan_term(query, child, &target.expression, &alias).ok()?,
                alias, columns,
            });
        }
        Some(result)
    }

    pub(in crate::session) fn matches(plans: &[Self], root: &Node) -> bool {
        let Node::Projection { input, .. } = root else { return false };
        let Node::ScalarApply { probes, .. } = input.as_ref() else { return false };
        probes.len() == plans.len() && probes.iter().zip(plans).all(|(probe, plan)| {
            if !matches!(probe.kind, ProbeKind::Scalar) || probe.independent { return false; }
            let mut node = &probe.input;
            let mut grouped = false;
            loop {
                match node {
                    Node::Aggregate { keys, sets, .. } if !grouped && keys.is_empty() && sets.is_empty() => grouped = true,
                    Node::Projection { .. } | Node::BindOuter { .. } | Node::ScalarSubquery { .. } => {}
                    Node::OneRow => return !grouped && matches!(plan, Self::Result(_)),
                    Node::FunctionScan { .. } => return grouped && matches!(plan, Self::FunctionAggregate { .. }),
                    _ => return false,
                }
                let Some(input) = node.unary_input() else { return false };
                node = input;
            }
        })
    }

    pub(super) fn render(&self, verbose: bool) -> Tree {
        match self {
            Self::Result(output) => {
                let mut node = Tree::node("Result");
                if verbose { node.detail(format!("Output: {output}")); }
                node
            }
            Self::FunctionAggregate { function, alias, columns, call, aggregate } => {
                let mut scan = Tree::node(format!("Function Scan on {function} {alias}"));
                let mut node = Tree::node("Aggregate");
                if verbose {
                    node.detail(format!("Output: {aggregate}"));
                    scan.detail(format!("Output: {columns}"));
                    scan.detail(format!("Function Call: {call}"));
                }
                node.child(scan);
                node
            }
        }
    }
}
