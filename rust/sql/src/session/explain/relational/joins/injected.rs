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

//! A projected outer value can be the key of a hash build or part of
//! a scan's output. Keep its qualification at the physical evaluation site.
use super::super::quote;
use super::*;

pub(in crate::session::explain) struct Labels {
    driver: Range,
    scan: Range,
    targets: Vec<String>,
    path: Path,
}
enum Path {
    Hash(Range, String),
    Filter { fields: Vec<String>, test: String },
}

impl Labels {
    pub(in super::super) fn capture(
        r: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        let (child, rest) = q.relations.split_last()?;
        let RangeTableEntry::Derived {
            query,
            lateral: true,
            ..
        } = child
        else {
            return None;
        };
        let [source] = query.relations.as_slice() else {
            return None;
        };
        if q.grouping.is_some()
            || !q.filter.is_empty()
            || q.options.distinct
            || !query.filter.is_empty()
            || query.limit.is_some()
            || query.grouping.is_some()
            || query.options.distinct
            || !query.order.is_empty()
        {
            return None;
        }
        let driver = Range::new(rest.first()?)?;
        let scan = Range::new(source)?;
        let fields = query
            .projection
            .iter()
            .map(|p| r.plan_term(Some(q), query, &p.expression, true).ok())
            .collect::<Option<Vec<_>>>()?;
        let labels = fields
            .iter()
            .zip(&query.projection)
            .map(|(field, p)| {
                if matches!(p.expression, Expr::Column(_)) {
                    field.clone()
                } else {
                    format!("({field})")
                }
            })
            .collect::<Vec<_>>();
        let mut inputs = vec![vec![]; rest.len()];
        inputs.push(labels.clone());
        let targets = q
            .projection
            .iter()
            .map(|p| r.input_plan_term(q, &inputs, &p.expression).ok())
            .collect::<Option<_>>()?;
        let path = match rest {
            [_, table]
                if !verbose
                    && !q.order.is_empty()
                    && matches!(query.projection.as_slice(),[p]
                if matches!(p.expression,Expr::OuterColumn{levels:1,..})) =>
            {
                Path::Hash(Range::new(table)?, labels.first()?.clone())
            }
            [_] if verbose
                && q.order.is_empty()
                && query
                    .projection
                    .iter()
                    .any(|t| t.expression.references_beyond(0)) =>
            {
                let Source::Join {
                    kind: JoinKind::Left,
                    conditions,
                    ..
                } = q.sources.single_root()?
                else {
                    return None;
                };
                let [test @ query::Predicate::Compare { .. }] = conditions.as_slice() else {
                    return None;
                };
                let test = r
                    .input_plan_term(
                        q,
                        &[vec![], fields.clone()],
                        &Expr::Predicate(Box::new(test.clone())),
                    )
                    .ok()?;
                Path::Filter { fields, test }
            }
            _ => return None,
        };
        Some(Self {
            driver,
            scan,
            targets,
            path,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        match self.path {
            Path::Hash(middle, label) => {
                let Node::Sort {
                    input,
                    keys,
                    presorted: 0,
                    ..
                } = node
                else {
                    return None;
                };
                let (driver, branch, c) = singleton::nested(project(input))?;
                if !c.lateral
                    || c.reuse != InnerReuse::Scan
                    || !matches!(c.output, JoinOutput::Matches)
                    || !c.predicates.is_empty()
                {
                    return None;
                }
                let Node::Join {
                    outer,
                    inner: Inner::Query(plan),
                    method:
                        JoinMethod::Hash {
                            outer: probe,
                            inner: key,
                        },
                    condition,
                } = branch
                else {
                    return None;
                };
                if condition.lateral
                    || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
                    || key.0 != 0
                    || condition.predicates.len() != 1
                {
                    return None;
                }
                let [probe] = probe.as_slice() else {
                    return None;
                };
                let (Node::BindOuter { input: scan }, [ProjectionItem::Forward(_)]) =
                    singleton::items(&plan.root)?
                else {
                    return None;
                };
                let col = ordered::input_name(access, outer, probe.0)?;
                let cond = format!(
                    "  Hash Cond: ({}.{col} = {label})",
                    quote(middle.alias.clone())
                );
                let hash = scope::wrap("Hash", vec![self.scan.path(access, scan, false)?]);
                let pair = scope::join(
                    "Hash Left Join",
                    Some(cond),
                    vec![middle.path(access, outer, false)?],
                    hash,
                );
                let rows = scope::join(
                    "Nested Loop",
                    None,
                    vec![self.driver.path(access, driver, false)?],
                    pair,
                );
                let mut sort = vec![
                    "Sort".into(),
                    format!(
                        "  Sort Key: {}",
                        ordered::Labels::keys(&self.targets, keys)?
                    ),
                ];
                child(&mut sort, rows);
                Some(sort)
            }
            Path::Filter { fields, test } => {
                let (driver, probe, c) = singleton::nested(node)?;
                if !c.lateral
                    || c.reuse != InnerReuse::Scan
                    || !matches!(c.output, JoinOutput::PreserveLeft { .. })
                    || !c.predicates.is_empty()
                {
                    return None;
                }
                let (Node::Filter { input, predicates }, items) = singleton::items(probe)? else {
                    return None;
                };
                if predicates.len() != 1 || items.len() != fields.len() {
                    return None;
                }
                let Node::BindOuter { input } = input.as_ref() else {
                    return None;
                };
                let rhs = vec![
                    self.scan.path(access, input, true)?,
                    format!("  Output: {}", fields.join(", ")),
                    format!("  Filter: {test}"),
                ];
                Some(scope::join(
                    "Nested Loop Left Join",
                    Some(format!("  Output: {}", self.targets.join(", "))),
                    parameterized::scan(&self.driver, access, driver)?,
                    rhs,
                ))
            }
        }
    }
}
