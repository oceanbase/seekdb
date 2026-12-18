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


//! Describe anonymous rows from VALUES after the planner has removed
//! intermediate projections. A CTE scan still exposes its named outputs.
use super::relational::Node;
use executor::plan::Inner;
use query::{ColumnRef, Expr, Function, Predicate, Query, RangeTableEntry, Source};
use sql_types::postgres::identifier::quote;

pub(super) enum Records {
    Scan { alias: String, width: usize, output: String },
    Join { cte: String, fields: String, width: usize, inner: usize, output: String, condition: String },
}

fn record_width(query: &Query<'_>) -> Option<usize> {
    let [RangeTableEntry::Derived { query, .. }] = query.relations.as_slice() else { return None };
    if !query.options.values_list { return None; }
    Some(query.projection.len())
}

fn row(name: &str, width: usize) -> String {
    let fields = (1..=width).map(|n| format!("{name}.column{n}")).collect::<Vec<_>>();
    format!("ROW({})", fields.join(", "))
}

fn values_width(q: &Query<'_>) -> Option<usize> {
    let [target] = q.projection.as_slice() else { return None };
    let Expr::Call { function: Function::WholeRow(_, 0), return_type, .. } = &target.expression else { return None };
    let width = return_type.record_fields()?.len();
    (record_width(q)? == width).then_some(width)
}

fn values_scan(mut node: &Node, width: usize, limit: bool) -> bool {
    if limit {
        let Node::Limit { input, .. } = node else { return false };
        node = input;
    }
    while let Node::Projection { input, .. } = node { node = input; }
    matches!(node, Node::Values { rows } if rows.first().is_some_and(|r| r.len() == width))
}

impl Records {
    pub(super) fn capture(resolver: catalog::Resolver<'_, '_>, mut q: &Query<'_>) -> Option<Self> {
        while let [RangeTableEntry::View { query, .. }] = q.relations.as_slice() {
            if !q.filter.is_empty() || q.projection.iter().any(|t| !matches!(t.expression, Expr::Column(_))) {
                return None;
            }
            q = query;
        }
        let name = |n: &[u8]| Some(quote(std::str::from_utf8(n).ok()?.to_owned()));
        let term = |expr: &Expr| resolver.plan_term(None, q, expr, true).ok();
        match q.relations.as_slice() {
            [RangeTableEntry::Derived { query, alias, .. }] if query.limit.is_some() => {
                let width = values_width(query)?;
                let output = q.projection.iter().map(|t| term(&t.expression)).collect::<Option<Vec<_>>>()?;
                Some(Self::Scan { alias: name(alias)?, width, output: output.join(", ") })
            }
            [RangeTableEntry::CommonTable { reference, .. }, RangeTableEntry::Derived { query, .. }]
                if reference.levels == 0 && query.limit.is_some() => {
                let def = q.common_tables.get(reference.index)?;
                if !def.materialized { return None; }
                let cte = name(&def.name)?;
                let fields = format!("{cte}.{}", name(&def.columns.first()?.name)?);
                let width = values_width(&def.query)?;
                let inner = values_width(query)?;
                let Source::Join { conditions, kind: query::JoinKind::Inner, .. } = q.sources.single_root()? else { return None };
                let [Predicate::Compare { left, right, .. }] = conditions.as_slice() else { return None };
                let field = |expr: &Expr| {
                    let Expr::Call { function: Function::Field(slot), operands, .. } = expr else { return None };
                    let [Expr::Column(ColumnRef::Column(var))] = operands.as_ref() else { return None };
                    if var.relation.0 == 0 { return term(expr); }
                    let (label, _) = var.column_type.sql_type.record_fields()?.get(*slot)?;
                    let input = row("\"*VALUES*\"", inner);
                    Some(format!("(({input})).{}", quote(label.clone())))
                };
                let condition = format!("({} = {})", field(left)?, field(right)?);
                let output = q.projection.iter().map(|t| field(&t.expression)).collect::<Option<Vec<_>>>()?;
                Some(Self::Join { cte, fields, width, inner, output: output.join(", "), condition })
            }
            _ => None,
        }
    }

    pub(super) fn render(self, plan: &Node) -> Option<Vec<String>> {
        let mut lines = Vec::new();
        let (indent, input) = match self {
            Self::Scan { alias, width, output } => {
                if !values_scan(plan, width, true) { return None; }
                lines.push(format!("Subquery Scan on {alias}"));
                lines.push(format!("  Output: {output}"));
                (2, width)
            }
            Self::Join { cte, fields, width, inner, output, condition } => {
                let Node::Join {
                    outer, inner: Inner::Query(child), method: executor::plan::JoinMethod::RecordHash { .. }, ..
                } = plan else { return None };
                if !values_scan(outer, width, false)
                    || !values_scan(&child.root, inner, true) { return None; }
                lines.push("Hash Join".into());
                lines.push(format!("  Output: {output}"));
                lines.push(format!("  Hash Cond: {condition}"));
                lines.push(format!("  CTE {cte}"));
                let scan = "\"*VALUES*_1\"";
                lines.push(format!("    ->  Values Scan on {scan}"));
                lines.push(format!("          Output: {}", row(scan, width)));
                lines.push(format!("  ->  CTE Scan on {cte}"));
                lines.push(format!("        Output: {fields}"));
                lines.push("  ->  Hash".into());
                lines.push(format!("        Output: ({})", row("\"*VALUES*\"", inner)));
                (8, inner)
            }
        };
        let prefix = " ".repeat(indent);
        let scan = "\"*VALUES*\"";
        let record = row(scan, input);
        lines.push(format!("{prefix}->  Limit"));
        lines.push(format!("{prefix}      Output: ({record})"));
        lines.push(format!("{prefix}      ->  Values Scan on {scan}"));
        lines.push(format!("{prefix}            Output: {record}"));
        Some(lines)
    }
}
