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

//! Display disjunctive join filters and their per-scan bitmap rechecks.
use super::super::quote;
use super::*;
use executor::plan::ScanAccess;
use query::{LogicalOperator as Op, Predicate};
use scalar::PhysicalExprKind as Kind;

pub(in super::super) struct Labels {
    ranges: [Range; 2],
    predicate: String,
}

fn disjunction(terms: &[String]) -> String {
    if let [one] = terms {
        one.clone()
    } else {
        format!("({})", terms.join(" OR "))
    }
}

fn restriction(access: &Access<'_>, scan: &Node, expr: &scalar::PhysicalExpr) -> Option<String> {
    let Kind::Or(terms) = expr.kind() else {
        return None;
    };
    let mut labels = Vec::new();
    for term in terms {
        let Kind::Call {
            function,
            arguments,
            ..
        } = term.kind()
        else {
            return None;
        };
        let [col, rhs] = arguments.as_ref() else {
            return None;
        };
        let name = ordered::input_name(access, scan, col.input_slot()?.0)?;
        let op = function.comparison()?.symbol();
        let Kind::Constant(v) = rhs.kind() else {
            return None;
        };
        labels.push(format!("({name} {op} {})", v.as_i64().ok()??));
    }
    Some(disjunction(&labels))
}

fn scan(access: &Access<'_>, range: &Range, node: &Node) -> Option<Vec<String>> {
    let Node::Filter { input, predicates } = node else {
        return Some(vec![range.scan_path(access, node, false, false)?]);
    };
    let [predicate] = predicates.as_slice() else {
        return None;
    };
    let filter = restriction(access, input, predicate)?;
    let Node::Scan {
        table,
        access: ScanAccess::BitmapOr(keys),
    } = input.as_ref()
    else {
        return Some(vec![
            range.scan_path(access, input, false, false)?,
            format!("  Filter: {filter}"),
        ]);
    };
    let binding = access.binding(table).ok()?;
    let (_, leaf) = binding.leaves().next()?;
    let mut tree = vec!["BitmapOr".to_string()];
    let mut groups = Vec::new();
    for (oid, key) in keys {
        let idx = leaf.indexes().iter().find(|i| i.oid == *oid)?;
        let index = quote(String::from_utf8(idx.name.clone()).ok()?);
        let column = binding.table.index_target(*oid).ok()?.column;
        let slot = binding
            .table
            .codec()
            .columns()
            .iter()
            .position(|c| c.id == column)?;
        let name = ordered::input_name(access, input, slot)?;
        let op = key.comparison.symbol();
        let values = key
            .bound
            .iter()
            .map(|v| Some(v.as_i64().ok()??.to_string()))
            .collect::<Option<Vec<_>>>()?;
        let terms = values
            .iter()
            .map(|v| format!("({name} {op} {v})"))
            .collect::<Vec<_>>();
        let clause = if let [term] = terms.as_slice() {
            term.clone()
        } else {
            let ty = binding.table.codec().columns()[slot]
                .column_type
                .sql_type
                .oid()
                .as_builtin()?;
            format!(
                "({name} {op} ANY ('{{{}}}'::{}[]))",
                values.join(","),
                ty.display_name()
            )
        };
        groups.push(disjunction(&terms));
        child(
            &mut tree,
            vec![
                format!("Bitmap Index Scan on {index}"),
                format!("  Index Cond: {clause}"),
            ],
        );
    }
    let check = disjunction(&groups);
    let mut lines = vec![
        format!(
            "Bitmap Heap Scan on {}",
            range.relation(access, table, false)?
        ),
        format!("  Recheck Cond: {check}"),
    ];
    if check != filter {
        lines.push(format!("  Filter: {filter}"))
    }
    child(&mut lines, tree);
    Some(lines)
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b] = q.relations.as_slice() else {
            return None;
        };
        let Source::Join {
            kind: JoinKind::Inner,
            conditions,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        let [p @ Predicate::Logical {
            operator: Op::Or, ..
        }] = conditions.as_slice()
        else {
            return None;
        };
        if !q.filter.is_empty() || !q.order.is_empty() || q.grouping.is_some() {
            return None;
        }
        let pred = Expr::Predicate(Box::new(p.clone()));
        let predicate = r.plan_term(None, q, &pred, true).ok()?;
        Some(Self {
            ranges: [Range::new(a)?, Range::new(b)?],
            predicate,
        })
    }
    pub(in super::super) fn render(
        self,
        access: &Access<'_>,
        mut root: &Node,
    ) -> Option<Vec<String>> {
        let mut reverse = false;
        while let Node::Projection { input, expressions } = root {
            if matches!(input.as_ref(), Node::Join { .. }) {
                if let Projection::Expressions { items, .. } = expressions {
                    reverse = matches!(items.first(),Some(ProjectionItem::Forward(slot)) if slot.0!=0)
                        && items
                            .iter()
                            .any(|i| matches!(i,ProjectionItem::Forward(slot) if slot.0==0));
                }
            }
            root = input;
        }
        let (outer, inner, cond) = singleton::nested(root)?;
        if cond.predicates.len() != 1
            || cond.reuse != InnerReuse::Materialize
            || cond.output != JoinOutput::Matches
        {
            return None;
        }
        let i = usize::from(reverse);
        let mut lines = vec![
            "Nested Loop".into(),
            format!("  Join Filter: {}", self.predicate),
        ];
        child(&mut lines, scan(access, &self.ranges[i], outer)?);
        let mut cached = vec!["Materialize".into()];
        child(&mut cached, scan(access, &self.ranges[1 - i], inner)?);
        child(&mut lines, cached);
        Some(lines)
    }
}
