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

//! Recover the logical output columns of a correlated record projection.
//! Physical probes and scans determine whether this rendering applies.
use super::super::{
    Access,
    relational::{Node, Range},
};
use super::{Tree, and};
use crate::rows::BindingId;
use catalog::Resolver;
use executor::plan::{PrimaryKeySelection, PrimaryScan, ProbeKind, ScanAccess};
use query::{ColumnRef, Expr, Function, Query};

struct ScanTerms {
    range: Range,
    filters: [Vec<String>; 2],
}

impl ScanTerms {
    fn capture(
        resolver: Resolver<'_, '_>,
        parent: Option<&Query<'_>>,
        query: &Query<'_>,
    ) -> Option<Self> {
        let [entry] = query.relations.as_slice() else {
            return None;
        };
        let range = Range::new(entry)?;
        let filters = |verbose| {
            query
                .filter
                .iter()
                .map(|p| {
                    let term = Expr::Predicate(Box::new(p.clone()));
                    resolver.plan_term(parent, query, &term, verbose).ok()
                })
                .collect::<Option<Vec<_>>>()
        };
        Some(Self {
            range,
            filters: [filters(false)?, filters(true)?],
        })
    }

    fn filter(&self, scan: &mut Tree, verbose: bool) {
        let terms = &self.filters[usize::from(verbose)];
        if !terms.is_empty() {
            scan.detail(format!("Filter: {}", and(terms)));
        }
    }
}

struct RecordProbe {
    scan: ScanTerms,
    output: Vec<String>,
}

pub(in crate::session) struct Assignment {
    outer: ScanTerms,
    inputs: Vec<String>,
    startup: Vec<String>,
    probes: Vec<RecordProbe>,
    alias: String,
}

fn sequential(mut node: &Node) -> Option<&BindingId> {
    loop {
        match node {
            Node::Projection { input, .. }
            | Node::Filter { input, .. }
            | Node::BindOuter { input } => node = input,
            Node::Scan {
                table,
                access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)),
            } => return Some(table),
            _ => return None,
        }
    }
}

impl Assignment {
    pub(in crate::session) fn capture(
        resolver: Resolver<'_, '_>,
        query: &Query<'_>,
        conditions: &[Expr],
    ) -> Option<Box<Self>> {
        if query.subqueries.is_empty() {
            return None;
        }
        let outer = ScanTerms::capture(resolver, None, query)?;
        let alias = super::ident(query.relations.first()?.visible_name()).ok()?;
        let mut inputs = Vec::new();
        let mut probes = Vec::new();
        for item in query.projection.iter().skip(1) {
            let Expr::Subquery { index, .. } = &item.expression else {
                return None;
            };
            if *index != probes.len() {
                return None;
            }
            let child = query.subqueries.get(*index)?;
            let [entry] = child.projection.as_slice() else {
                return None;
            };
            let Expr::Call {
                function: Function::Record,
                operands,
                ..
            } = &entry.expression
            else {
                return None;
            };
            let scan = ScanTerms::capture(resolver, Some(query), child)?;
            let output = operands
                .iter()
                .map(|expr| resolver.plan_term(Some(query), child, expr, true).ok())
                .collect::<Option<Vec<_>>>()?;
            let mut collect = |var, level| {
                if level == 1 {
                    let expr = Expr::Column(ColumnRef::Column(var));
                    if let Ok(name) = resolver.plan_term(None, query, &expr, true) {
                        if !inputs.contains(&name) {
                            inputs.push(name);
                        }
                    }
                }
                None
            };
            for term in &child.filter {
                term.clone().substitute_columns(&mut collect);
            }
            entry.expression.clone().substitute_columns(&mut collect);
            probes.push(RecordProbe { scan, output });
        }
        let startup = conditions
            .iter()
            .map(|e| resolver.plan_term(None, query, e, true).ok())
            .collect::<Option<Vec<_>>>()?;
        Some(Box::new(Self {
            outer,
            inputs,
            startup,
            probes,
            alias,
        }))
    }

    pub(super) fn render(
        &self,
        access: &Access<'_>,
        node: &Node,
        command: &str,
        verbose: bool,
    ) -> Option<Tree> {
        let Node::Projection { input, .. } = node else {
            return None;
        };
        // A row filter can wrap the lazy scalar slots. Its expressions are
        // rendered from the bound outer scope alongside the base scan.
        let mut input = input.as_ref();
        while let Node::Filter { input: child, .. } = input {
            input = child;
        }
        let Node::ScalarApply { outer, probes } = input else {
            return None;
        };
        if self.probes.len() != probes.len() || probes.is_empty() {
            return None;
        }
        let binding = sequential(outer)?;
        let target = self.outer.range.relation(access, binding, verbose)?;
        let locator = super::row_identity(&access.binding(binding).ok()?.table, &self.alias).ok()?;
        let mut root = Tree::node(format!("{command} on {target}"));
        let scan_label = self.outer.range.scan(access, binding, verbose)?;
        let mut output = Vec::new();
        let mut children = Vec::new();
        for (i, (probe, terms)) in probes.iter().zip(&self.probes).enumerate() {
            if probe.independent || !matches!(probe.kind, ProbeKind::Scalar) {
                return None;
            }
            let label = format!("SubPlan multiexpr_{}", i + 1);
            let mut child = Tree::node(terms.scan.range.scan(
                access,
                sequential(&probe.input)?,
                verbose,
            )?);
            if verbose {
                child.detail(format!("Output: {}", terms.output.join(", ")));
                for n in 1..=terms.output.len() {
                    output.push(format!("({label}).col{n}"));
                }
            }
            terms.scan.filter(&mut child, verbose);
            children.push((label, child));
        }
        let mut result = Tree::node(if self.startup.is_empty() {
            scan_label.as_str()
        } else {
            "Result"
        });
        if verbose {
            for (name, _) in &children {
                output.push(format!("(rescan {name})"));
            }
            output.extend(locator.iter().cloned());
            result.detail(format!("Output: {}", output.join(", ")));
        }
        if self.startup.is_empty() {
            self.outer.filter(&mut result, verbose);
        } else {
            result.detail(format!("One-Time Filter: {}", and(&self.startup)));
            let mut scan = Tree::node(scan_label);
            if verbose {
                let mut inputs = self.inputs.clone();
                super::extend_fields(&mut inputs, locator);
                scan.detail(format!("Output: {}", inputs.join(", ")));
            }
            self.outer.filter(&mut scan, verbose);
            result.child(scan);
        }
        for (name, child) in children {
            result.subplan(&name, &child);
        }
        root.child(result);
        Some(root)
    }
}
