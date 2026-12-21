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

//! Describe the relations removed by a constant-false join gate.
use super::*;
use query::Predicate;
use scalar::PhysicalExprKind as Kind;
use sql_types::postgres::identifier::quote;

pub(in super::super) struct Labels {
    names: Vec<String>,
    output: Option<String>,
}

fn simple(q: &Query<'_>) -> bool {
    q.limit.is_none()
        && q.order.is_empty()
        && !q.options.distinct
        && q.set.is_none()
        && q.grouping.is_none()
        && q.having.is_empty()
        && q.lock.is_none()
        && q.common_tables.is_empty()
        && q.subqueries.is_empty()
        && q.projection
            .iter()
            .all(|p| !matches!(p.expression, Expr::Aggregate(_)))
}

fn rejects(q: &Query<'_>, id: SourceId) -> bool {
    match q.sources.get(id) {
        Some(Source::Join {
            kind: JoinKind::Inner,
            left,
            right,
            conditions,
            ..
        }) => {
            conditions
                .iter()
                .any(|test| matches!(test, Predicate::Truth(Expr::Boolean(false))))
                || rejects(q, *left)
                || rejects(q, *right)
        }
        Some(Source::Table(i)) => {
            matches!(q.relations.get(i.0),Some(RangeTableEntry::Derived{query:sub,lateral:false,..})
            if simple(sub) && sub.sources.roots.iter().any(|id| rejects(sub,*id)))
        }
        _ => false,
    }
}

// A pulled-up query contributes range table entries after the parent's
// entries. A bounded subquery retains its own name at the join boundary.
pub(super) fn relations(q: &Query<'_>, names: &mut Vec<String>) -> Option<()> {
    let mut pulled = vec![];
    for e in &q.relations {
        match e {
            RangeTableEntry::Derived {
                query: sub,
                lateral: false,
                ..
            } if simple(sub) => pulled.push(sub),
            RangeTableEntry::Table(_) | RangeTableEntry::Derived { .. } => {
                names.push(quote(std::str::from_utf8(e.visible_name()).ok()?.into()))
            }
            _ => return None,
        }
    }
    if q.relations.is_empty() {
        names.push("*RESULT*".into());
    }
    for sub in pulled {
        relations(sub, names)?;
    }
    Some(())
}

impl Labels {
    pub(in super::super) fn capture(
        r: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        let conflict = q.filter.len() >= 2 && codegen::contradiction(&q.filter);
        if !simple(q)
            || !conflict
                && (q.relations.len() < 2 || !q.sources.roots.iter().any(|id| rejects(q, *id)))
        {
            return None;
        }
        let mut names = vec![];
        relations(q, &mut names)?;
        let output = if verbose {
            let labels = q
                .projection
                .iter()
                .map(|t| r.plan_term(None, q, &t.expression, true).ok())
                .collect::<Option<Vec<_>>>()?;
            Some(labels.join(", "))
        } else {
            None
        };
        Some(Self { names, output })
    }

    pub(super) fn branch(tree: &Tree, node: &Node) -> Option<Vec<String>> {
        let mut ranges = Vec::new();
        points::ranges(tree, &mut ranges)?;
        let names = ranges
            .into_iter()
            .map(|range| super::super::quote(range.alias.clone()))
            .collect();
        Self {
            names,
            output: None,
        }
        .render(node)
    }

    pub(in super::super) fn render(self, node: &Node) -> Option<Vec<String>> {
        let Node::Filter { input, predicates } = node else {
            return None;
        };
        let [test] = predicates.as_slice() else {
            return None;
        };
        let expr = match test.kind() {
            Kind::Truth(e) => e,
            _ => test,
        };
        if !matches!(**input, Node::OneRow)
            || !matches!(expr.kind(),Kind::Constant(v) if v.as_i64().ok()==Some(Some(0)))
        {
            return None;
        }
        let mut lines = vec!["Result".into()];
        if let Some(output) = self.output {
            lines.push(format!("  Output: {output}"));
        }
        let kind = if self.names.len() == 1 {
            "Scan"
        } else {
            "Join"
        };
        lines.push(format!("  Replaces: {kind} on {}", self.names.join(", ")));
        lines.push("  One-Time Filter: false".into());
        Some(lines)
    }
}
