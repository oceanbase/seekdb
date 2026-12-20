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

//! Describe the selected VALUES driving keys and their heap index probe.
use super::{plan, quote, Access, Expr, Node, Predicate, Query, Range, RangeTableEntry};

pub(super) struct Labels {
    probes: Vec<Subplan>,
    range: Range,
    columns: Vec<String>,
    keys: Vec<String>,
}

fn outputs(n: usize) -> Vec<String> {
    (1..=n)
        .map(|i| format!(r#""*VALUES*".column{i}"#))
        .collect()
}

impl Labels {
    pub(super) fn capture(resolver: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        if let [source, RangeTableEntry::Derived { query, .. }] = q.relations.as_slice() {
            if !query.options.values_list || query.projection.len() != 1 {
                return None;
            }
            let [Predicate::Compare {
                left: Expr::Column(query::ColumnRef::Column(a)),
                right: Expr::Column(query::ColumnRef::Column(b)),
                operator,
                ..
            }] = q.filter.as_slice()
            else {
                return None;
            };
            if codegen::key_comparison(*operator) != Some(query::Comparison::Eq) {
                return None;
            }
            let value = if a.relation.0 == 0 { b } else { a };
            let ty = resolver
                .format_type(value.column_type.sql_type.oid(), None)
                .ok()?;
            return Some(Self {
                range: Range::new(source)?,
                columns: Vec::new(),
                probes: Vec::new(),
                keys: vec![format!(r#"("*VALUES*".column1)::{ty}"#)],
            });
        }
        let [source] = q.relations.as_slice() else {
            return None;
        };
        let [child] = q.subqueries.as_slice() else {
            return None;
        };
        let [Predicate::Compare {
            left,
            operator,
            right: Expr::Quantified { any: true, .. },
            ..
        }] = q.filter.as_slice()
        else {
            return None;
        };
        if codegen::key_comparison(*operator) != Some(query::Comparison::Eq) {
            return None;
        }
        let fields = match left {
            Expr::Row(fields) => fields.as_slice(),
            _ => std::slice::from_ref(left),
        };
        let columns = fields
            .iter()
            .map(|c| resolver.plan_term(None, q, c, false).ok())
            .collect::<Option<Vec<_>>>()?;
        let values = if child.options.values_list {
            child
        } else {
            let [RangeTableEntry::Derived { query, .. }] = child.relations.as_slice() else {
                return None;
            };
            if !query.options.values_list || !child.filter.is_empty() {
                return None;
            }
            query.as_ref()
        };
        let probes = Subplan::capture(resolver, q, values)?;
        let mut keys = outputs(values.projection.len());
        if !child.options.values_list {
            keys = resolver.projected_terms(child, &keys).ok()?.0;
        }
        if keys.len() != columns.len() {
            return None;
        }
        Some(Self {
            range: Range::new(source)?,
            columns,
            keys,
            probes,
        })
    }

    pub(super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        if let Node::Filter { input, .. } = node {
            if self.columns.is_empty() {
                let Node::Projection { input, .. } = input.as_ref() else {
                    return None;
                };
                let Node::IndexNestedLoopJoin(join) = input.as_ref() else {
                    return None;
                };
                if !matches!(join.outer.as_ref(), Node::Values { .. }) {
                    return None;
                }
                let table = &join.inner.table;
                let binding = access.binding(table).ok()?;
                let index = binding
                    .table
                    .indexes()
                    .iter()
                    .find(|d| d.oid == join.inner.index)?;
                let name = quote(String::from_utf8(index.name.clone()).ok()?);
                let column = binding
                    .table
                    .codec()
                    .columns()
                    .iter()
                    .find(|c| c.id == index.column)?;
                let key = quote(String::from_utf8(column.name.clone()).ok()?);
                let relation = self.range.relation(access, table, false)?;
                return Some(vec![
                    "Nested Loop".into(),
                    r#"  ->  Values Scan on "*VALUES*""#.into(),
                    format!("  ->  Index Scan using {name} on {relation}"),
                    format!("        Index Cond: ({key} = {})", self.keys[0]),
                ]);
            }
            let Node::ScalarApply { outer, probes } = input.as_ref() else {
                return None;
            };
            let [probe] = probes.as_slice() else {
                return None;
            };
            if probe.independent
                || !matches!(probe.kind, plan::ProbeKind::RowTest { any: true, .. })
                || !matches!(probe.input, Node::ValueRows { .. })
            {
                return None;
            }
            let Node::Scan {
                table,
                access:
                    plan::ScanAccess::Table(plan::PrimaryScan::Serial(plan::PrimaryKeySelection::Full)),
            } = outer.as_ref()
            else {
                return None;
            };
            let [column] = self.columns.as_slice() else {
                return None;
            };
            let mut lines = vec![
                "Nested Loop Semi Join".into(),
                format!("  ->  {}", self.range.scan(access, table, false)?),
                r#"  ->  Values Scan on "*VALUES*""#.into(),
                format!(
                    "        Filter: ({}.{} = column1)",
                    quote(self.range.alias),
                    column
                ),
            ];
            Subplan::append(&self.probes, access, &probe.input, 8, &mut lines)?;
            return Some(lines);
        }
        let Node::IndexNestedLoopJoin(join) = node else {
            return None;
        };
        let table = &join.inner.table;
        let binding = access.binding(table).ok()?;
        let index = binding
            .table
            .indexes()
            .iter()
            .find(|i| i.oid == join.inner.index)?;
        let name = quote(String::from_utf8(index.name.clone()).ok()?);
        let relation = self.range.relation(access, table, false)?;
        if join.condition.predicates.len() != self.keys.len() || join.outer_slot.0 != 0 {
            return None;
        }
        let mut lines = vec!["Nested Loop".to_owned()];
        let (mut input, mut pad) = match join.outer.as_ref() {
            Node::Aggregate {
                hashed: true,
                input,
                keys,
                ..
            } if keys.len() == self.keys.len() => {
                lines.push("  ->  HashAggregate".into());
                lines.push(format!("        Group Key: {}", self.keys.join(", ")));
                (input.as_ref(), 8)
            }
            Node::Distinct { input, .. } => {
                let Node::Sort { input, keys, .. } = input.as_ref() else {
                    return None;
                };
                if keys.len() != self.keys.len()
                    || keys.iter().any(|k| k.descending || k.nulls_first)
                {
                    return None;
                }
                lines.push("  ->  Unique".into());
                lines.push("        ->  Sort".into());
                let targets = self
                    .keys
                    .iter()
                    .map(|k| {
                        if k.starts_with('(') {
                            format!("({k})")
                        } else {
                            k.clone()
                        }
                    })
                    .collect::<Vec<_>>();
                lines.push(format!("              Sort Key: {}", targets.join(", ")));
                (input.as_ref(), 14)
            }
            _ => return None,
        };
        loop {
            match input {
                Node::Limit { input: next, .. } => {
                    lines.push(format!("{}->  Limit", " ".repeat(pad)));
                    pad += 6;
                    input = next;
                }
                Node::Projection { input: next, .. } => input = next,
                Node::Values { .. } | Node::ValueRows { .. } => break,
                _ => return None,
            }
        }
        lines.push(format!(
            r#"{}->  Values Scan on "*VALUES*""#,
            " ".repeat(pad)
        ));
        Subplan::append(&self.probes, access, input, pad + 6, &mut lines)?;
        lines.push(format!("  ->  Index Scan using {name} on {relation}"));
        lines.push(format!(
            "        Index Cond: ({} = {})",
            self.columns[0], self.keys[0]
        ));
        for (key, column) in self.keys.iter().zip(&self.columns).skip(1) {
            lines.push(format!("        Filter: ({key} = {column})"));
        }
        Some(lines)
    }
}

struct Subplan {
    branch: usize,
    access: NestedAccess,
}

enum NestedAccess {
    Result,
    Lookup(Range, String),
    Filter(Range, String),
}

fn quantified(expr: &Expr) -> bool {
    matches!(expr,Expr::Predicate(p) if matches!(p.as_ref(),Predicate::Compare {
        right:Expr::Quantified{any:true,..},..
    })) || expr.any_child(quantified)
}

impl Subplan {
    fn capture(
        resolver: catalog::Resolver<'_, '_>,
        parent: &Query<'_>,
        values: &Query<'_>,
    ) -> Option<Vec<Self>> {
        let mut probes = Vec::new();
        if let query::SetInput::Compound(branches) = &values.set.as_ref()?.input {
            for (branch, cell) in branches.iter().enumerate() {
                if cell.query.subqueries.is_empty() {
                    continue;
                }
                let [child] = cell.query.subqueries.as_slice() else {
                    return None;
                };
                let [item] = cell.query.projection.as_slice() else {
                    return None;
                };
                if !quantified(&item.expression) {
                    return None;
                }
                let access = match (child.relations.as_slice(), child.filter.as_slice()) {
                    ([], []) => NestedAccess::Result,
                    (
                        [source],
                        [Predicate::Compare {
                            left,
                            operator,
                            right: Expr::OuterColumn { value, levels: 2 },
                            ..
                        }],
                    ) if codegen::key_comparison(*operator) == Some(query::Comparison::Eq) => {
                        let base = resolver.plan_term(None, child, left, false).ok()?;
                        let key = resolver
                            .plan_term(None, parent, &Expr::Column(value.clone()), true)
                            .ok()?;
                        NestedAccess::Lookup(Range::new(source)?, format!("({base} = {key})"))
                    }
                    ([source], [filter]) => {
                        let range = Range::new(source)?;
                        let term =
                            super::super::filter(resolver, child, &range.alias, filter).ok()?;
                        NestedAccess::Filter(range, term)
                    }
                    _ => return None,
                };
                probes.push(Self { branch, access });
            }
        }
        Some(probes)
    }

    fn append(
        probes: &[Self],
        access: &Access<'_>,
        node: &Node,
        pad: usize,
        lines: &mut Vec<String>,
    ) -> Option<()> {
        if probes.is_empty() {
            return Some(());
        }
        let Node::ValueRows { children } = node else {
            return None;
        };
        let prefix = " ".repeat(pad);
        for (number, label) in probes.iter().enumerate() {
            let mut cell = children.get(label.branch)?;
            while let Node::Projection { input, .. } = cell {
                cell = input
            }
            let Node::ScalarApply { probes, .. } = cell else {
                return None;
            };
            let [probe] = probes.as_slice() else {
                return None;
            };
            if !matches!(probe.kind, plan::ProbeKind::Array(_)) {
                return None;
            }
            let mut scan = &probe.input;
            while let Node::Projection { input, .. }
            | Node::BindOuter { input }
            | Node::Filter { input, .. } = scan
            {
                scan = input
            }
            lines.push(format!("{prefix}SubPlan any_{}", number + 1));
            match (&label.access, scan) {
                (
                    NestedAccess::Filter(range, term),
                    Node::Scan {
                        table,
                        access:
                            plan::ScanAccess::Table(plan::PrimaryScan::Serial(
                                plan::PrimaryKeySelection::Full,
                            )),
                    },
                ) => {
                    lines.push(format!(
                        "{prefix}  ->  {}",
                        range.scan(access, table, false)?
                    ));
                    lines.push(format!("{prefix}        Filter: {term}"));
                }
                (NestedAccess::Result, Node::OneRow) => lines.push(format!("{prefix}  ->  Result")),
                (
                    NestedAccess::Lookup(range, term) | NestedAccess::Filter(range, term),
                    Node::Scan {
                        table,
                        access: plan::ScanAccess::Secondary { index, key },
                    },
                ) => {
                    let binding = access.binding(table).ok()?;
                    let descriptor = binding.table.indexes().iter().find(|d| d.oid == *index)?;
                    let name = quote(String::from_utf8(descriptor.name.clone()).ok()?);
                    let rel = range.relation(access, table, false)?;
                    let attr = match (&label.access, key) {
                        (
                            NestedAccess::Lookup(..),
                            plan::IndexSearch::Outer { covered: true, .. },
                        ) => "Index Cond",
                        (NestedAccess::Filter(..), plan::IndexSearch::Tuple(t))
                            if matches!(
                                t.heap,
                                Some(plan::HeapFetch::Member { covered: true, .. })
                            ) && !t.bitmap =>
                        {
                            "Filter"
                        }
                        _ => return None,
                    };
                    lines.push(format!(
                        "{prefix}  ->  Index Only Scan using {name} on {rel}"
                    ));
                    lines.push(format!("{prefix}        {attr}: {term}"));
                }
                _ => return None,
            }
        }
        Some(())
    }
}

pub(super) struct ProbeFilter {
    probe: Range,
    build: Range,
    term: String,
}

impl ProbeFilter {
    pub(super) fn capture(resolver: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b] = q.relations.as_slice() else {
            return None;
        };
        let [filter @ Predicate::Truth(Expr::Call {
            function: query::Function::ArrayComparison { .. },
            operands,
            ..
        })] = q.filter.as_slice()
        else {
            return None;
        };
        let [Expr::Column(query::ColumnRef::Column(v)), Expr::Literal(_)] = operands.as_ref()
        else {
            return None;
        };
        let (probe, build) = if v.relation.0 == 0 { (a, b) } else { (b, a) };
        let probe = Range::new(probe)?;
        let term = super::super::filter(resolver, q, &probe.alias, filter).ok()?;
        Some(Self {
            probe,
            build: Range::new(build)?,
            term,
        })
    }

    pub(super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Join {
            outer,
            inner: plan::Inner::Table(b),
            method:
                plan::JoinMethod::Hash {
                    outer: keys,
                    inner: key,
                },
            condition,
        } = node
        else {
            return None;
        };
        let Node::Filter { input, predicates } = outer.as_ref() else {
            return None;
        };
        if predicates.len() != 1
            || condition.predicates.len() != 1
            || condition.output != plan::JoinOutput::Matches
            || condition.left_nulls.is_some()
        {
            return None;
        }
        let a = super::base(input)?;
        let [left] = keys.as_slice() else { return None };
        let qualified = |table, slot: usize, range: &Range| {
            let binding = access.binding(table).ok()?;
            let col = binding.table.codec().columns().get(slot)?;
            Some(format!(
                "{}.{}",
                quote(range.alias.clone()),
                quote(String::from_utf8(col.name.clone()).ok()?)
            ))
        };
        let lhs = qualified(a, left.0, &self.probe)?;
        let rhs = qualified(b, key.0, &self.build)?;
        Some(vec![
            "Hash Join".into(),
            format!("  Hash Cond: ({lhs} = {rhs})"),
            format!("  ->  {}", self.probe.scan(access, a, false)?),
            format!("        Filter: {}", self.term),
            "  ->  Hash".into(),
            format!("        ->  {}", self.build.scan(access, b, false)?),
        ])
    }
}
