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
        if let query::SetInput::Compound(branches) = &values.set.as_ref()?.input {
            if branches.iter().any(|b| !b.query.subqueries.is_empty()) {
                return None;
            }
        }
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
            return Some(vec![
                "Nested Loop Semi Join".into(),
                format!("  ->  {}", self.range.scan(access, table, false)?),
                r#"  ->  Values Scan on "*VALUES*""#.into(),
                format!(
                    "        Filter: ({}.{} = column1)",
                    quote(self.range.alias),
                    column
                ),
            ]);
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
