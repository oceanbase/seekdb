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
            codegen::contradiction(conditions)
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
    let mut catalog_inputs = vec![];
    for e in &q.relations {
        match e {
            RangeTableEntry::Derived {
                query: sub,
                lateral: false,
                ..
            } if simple(sub) => pulled.push(sub),
            RangeTableEntry::Table(_) | RangeTableEntry::Derived { .. } => {
                if let RangeTableEntry::Table(t) = e {
                    if let Some(inputs) = catalog::SystemView::from_oid(t.id)
                        .and_then(|view| view.source_aliases()) {
                        catalog_inputs.extend(inputs.into_iter().map(str::to_owned));
                        continue;
                    }
                }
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
    names.extend(catalog_inputs);
    Some(())
}

impl Labels {
    pub(in super::super) fn capture(
        r: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        let conflict = codegen::contradiction(&q.filter);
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
                .map(|t| {
                    if let Expr::Column(ColumnRef::Column(v)) = &t.expression {
                        if let RangeTableEntry::Table(source) = q.relations.get(v.relation.0)? {
                            if let Some(term) = catalog::SystemView::from_oid(source.id)
                                .and_then(|view| view.source_expression(v.catalog_id()?.0)) {
                                return Some(term);
                            }
                        }
                    }
                    r.plan_term(None, q, &t.expression, true).ok()
                })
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
        if !self.names.is_empty() {
            lines.push(format!("  Replaces: {kind} on {}", self.names.join(", ")));
        }
        lines.push("  One-Time Filter: false".into());
        Some(lines)
    }
}

pub(in crate::session::explain) struct Lateral {
    driver: Driver,
    output: String,
    empty: Labels,
}

enum Driver {
    Scan(Range),
    Constant(String),
}

impl Lateral {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let (tail, prior) = q.relations.split_last()?;
        let RangeTableEntry::Derived {
            query: rhs,
            lateral: true,
            ..
        } = tail
        else {
            return None;
        };
        if !simple(q)
            || !simple(rhs)
            || !q.filter.is_empty()
            || !matches!(
                rhs.filter.as_slice(),
                [Predicate::Truth(Expr::Boolean(false))]
            )
        {
            return None;
        }
        let mut inputs = vec![vec![]; prior.len()];
        let driver = match prior {
            [table] => Driver::Scan(Range::new(table)?),
            [_, _] if rhs.relations.is_empty() => {
                for (i, item) in prior.iter().enumerate() {
                    let RangeTableEntry::Derived { query: row, .. } = item else {
                        return None;
                    };
                    let [target] = row.projection.as_slice() else {
                        return None;
                    };
                    if !row.relations.is_empty()
                        || !matches!(target.expression, Expr::SignedInteger { .. })
                    {
                        return None;
                    }
                    let field = r.plan_term(None, row, &target.expression, true).ok()?;
                    inputs[i].push(if i == 0 { field } else { format!("({field})") });
                }
                Driver::Constant(inputs[1][0].trim_matches(&['(', ')'][..]).to_owned())
            }
            _ => return None,
        };
        let mut names = Vec::new();
        if !rhs.relations.is_empty() {
            relations(rhs, &mut names)?;
        }
        let mut fields = Vec::new();
        let mut labels = Vec::new();
        for target in &rhs.projection {
            let e = &target.expression;
            let field = match e {
                Expr::OuterColumn { levels: 1, value } => r
                    .input_plan_term(q, &inputs, &Expr::Column(value.clone()))
                    .ok()?,
                _ => r.plan_term(Some(q), rhs, e, true).ok()?,
            };
            labels.push(if matches!(e, Expr::Column(_)) {
                field.clone()
            } else {
                format!("({field})")
            });
            fields.push(field);
        }
        inputs.push(labels);
        let output = q
            .projection
            .iter()
            .map(|t| r.input_plan_term(q, &inputs, &t.expression).ok())
            .collect::<Option<Vec<_>>>()?
            .join(", ");
        Some(Self {
            driver,
            output,
            empty: Labels {
                names,
                output: Some(fields.join(", ")),
            },
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (outer, inner, c) = singleton::nested(node)?;
        if c.lateral || !matches!(c.output, JoinOutput::PreserveLeft { .. }) {
            return None;
        }
        let mut lines = vec![
            "Nested Loop Left Join".into(),
            format!("  Output: {}", self.output),
        ];
        match c.predicates.as_slice() {
            [test] if matches!(test.kind(),Kind::Truth(e) if matches!(e.kind(),Kind::Constant(v) if v.as_i64().ok()==Some(Some(0)))) => {
                lines.push("  Join Filter: false".into())
            }
            [] => {}
            _ => return None,
        }
        let driver = match self.driver {
            Driver::Scan(range) => parameterized::scan(&range, access, outer)?,
            Driver::Constant(value) => {
                let (source, _) = singleton::items(outer)?;
                let (Node::OneRow, [ProjectionItem::Constant(actual)]) = singleton::items(source)?
                else {
                    return None;
                };
                if actual.as_i64().ok()??.to_string() != value {
                    return None;
                }
                vec!["Result".into(), format!("  Output: {value}")]
            }
        };
        child(&mut lines, driver);
        child(&mut lines, self.empty.render(inner)?);
        Some(lines)
    }
}
