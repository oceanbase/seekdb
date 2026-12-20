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
use super::Access;
use executor::plan::{PrimaryKeySelection, PrimaryScan, ScanAccess};
use executor::plan::ProbeKind;
use query::{Expr, Function, Query, RangeTableEntry};

pub(in crate::session) enum ReturningSubplan {
    Result(String),
    ScanAggregate {
        oid: catalog::Oid,
        slot: Option<usize>,
        name: String,
        qualified: String,
        alias: String,
        columns: String,
        filter: String,
        aggregate: String,
    },
    FunctionAggregate {
        function: String,
        alias: String,
        columns: String,
        call: String,
        aggregate: String,
    },
}

impl ReturningSubplan {
    pub(in crate::session) fn capture(access: &Access<'_>, query: &Query<'_>, ranges: &[String]) -> Option<Vec<Self>> {
        let resolver = access.resolver().ok()?;
        let mut aliases = ranges.iter().cloned().collect::<std::collections::BTreeSet<_>>();
        aliases.insert(std::str::from_utf8(query.relations.first()?.visible_name()).ok()?.to_owned());
        let mut result = Vec::new();
        for child in &query.subqueries {
            let [target] = child.projection.as_slice() else { return None };
            if child.relations.is_empty() && child.filter.is_empty() && child.set.is_none() && child.limit.is_none() {
                result.push(Self::Result(resolver.plan_term(Some(query), child, &target.expression, true).ok()?));
                continue;
            }
            let [entry] = child.relations.as_slice() else { return None };
            if !target.expression.contains_aggregate() || !child.having.is_empty() { return None; }
            let name = std::str::from_utf8(entry.visible_name()).ok()?;
            let mut unique = name.to_owned();
            let mut suffix = 0;
            while !aliases.insert(unique.clone()) {
                suffix += 1;
                unique = format!("{name}_{suffix}");
            }
            let alias = quote(unique);
            if let RangeTableEntry::Table(table) = entry {
                let name = ident(&table.name).ok()?;
                let (slot, qualified, fields) = if table.id == catalog::Oid::INVALID {
                    let (slot, cte) = access.common.iter().enumerate().find(|(_, c)| c.name == table.name)?;
                    let fields = cte.columns.iter().map(|c| ident(&c.name).ok()).collect::<Option<Vec<_>>>()?;
                    (Some(slot), name.clone(), fields)
                } else {
                    let base = resolver.stored_relation(table).ok()?.open_for_scan().ok()?;
                    (None, super::relation(&base, true), resolver.plan_attributes(table.id).ok()?)
                };
                let (aggregate, filter) = resolver.scan_aggregate(&[query], child, &target.expression, &alias, &fields).ok()?;
                let columns = fields.iter().map(|f| format!("{alias}.{f}")).collect::<Vec<_>>().join(", ");
                result.push(Self::ScanAggregate { oid: table.id, slot, name, qualified, alias, columns, filter, aggregate });
                continue;
            }
            let RangeTableEntry::Generator { argument, columns, ordinality: false, .. } = entry else { return None };
            if !child.filter.is_empty() { return None; }
            let Expr::Call { function, .. } = argument else { return None };
            let oid = match function {
                Function::Procedure(proc) => proc.oid,
                Function::Sql { oid, .. } => *oid,
                _ => return None,
            };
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
        probes.len() == plans.len() && probes.iter().zip(plans).all(|(probe, plan)| plan.matches_probe(probe))
    }

    pub(super) fn matches_probe(&self, probe: &executor::plan::ScalarProbe<crate::rows::BindingId, catalog::Oid>) -> bool {
        if !matches!(probe.kind, ProbeKind::Scalar) || probe.independent { return false; }
        let mut node = &probe.input;
        let mut grouped = false;
        loop {
            match node {
                Node::Aggregate { keys, sets, .. } if !grouped && keys.is_empty() && sets.is_empty() => grouped = true,
                Node::Projection { .. } | Node::BindOuter { .. } | Node::ScalarSubquery { .. } => {}
                Node::Filter { .. } if grouped && matches!(self, Self::ScanAggregate { .. }) => {}
                Node::Scan { table, access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)) } =>
                    return grouped && matches!(self, Self::ScanAggregate { oid, slot, .. }
                        if table.version.oid == *oid && table.common_slot() == *slot),
                Node::OneRow => return !grouped && matches!(self, Self::Result(_)),
                Node::FunctionScan { .. } => return grouped && matches!(self, Self::FunctionAggregate { .. }),
                _ => return false,
            }
            let Some(input) = node.unary_input() else { return false };
            node = input;
        }
    }

    pub(super) fn render(&self, verbose: bool) -> Tree {
        match self {
            Self::Result(output) => {
                let mut node = Tree::node("Result");
                if verbose { node.detail(format!("Output: {output}")); }
                node
            }
            Self::ScanAggregate { slot, name, qualified, alias, columns, filter, aggregate, .. } => {
                let kind = if slot.is_some() { "CTE" } else { "Seq" };
                let relation = if verbose { qualified } else { name };
                let mut label = format!("{kind} Scan on {relation}");
                if name != alias { label.push_str(&format!(" {alias}")); }
                let mut scan = Tree::node(label);
                let mut node = Tree::node("Aggregate");
                if verbose {
                    node.detail(format!("Output: {aggregate}"));
                    scan.detail(format!("Output: {columns}"));
                }
                if !filter.is_empty() { scan.detail(format!("Filter: {filter}")); }
                node.child(scan);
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
