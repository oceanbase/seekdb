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

//! Match each correlated UNION ALL arm with its local scan and predicates.
use super::super::super::quote;
use super::*;
use std::collections::HashSet;

enum Driver {
    Table(Range),
    Function(String),
}

struct Arm {
    range: Range,
    filters: Vec<String>,
    distinct: Option<(String, String)>,
}

pub(in crate::session::explain) struct Labels {
    driver: Driver,
    arms: Vec<Arm>,
}

impl Labels {
    pub(in crate::session::explain::relational) fn capture(
        r: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
    ) -> Option<Self> {
        let [outer, RangeTableEntry::Derived {
            query,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        let set = query.set.as_ref()?;
        if set.operator != sql_types::query::SetOperator::UnionAll
            || !q.filter.is_empty()
            || !q.order.is_empty()
            || q.grouping.is_some()
            || q.options.distinct
        {
            return None;
        }
        let query::SetInput::Compound(branches) = &set.input else {
            return None;
        };
        let mut names = HashSet::from([String::from_utf8(outer.visible_name().to_vec()).ok()?]);
        let driver = match outer {
            RangeTableEntry::Generator {
                argument:
                    Expr::Call {
                        function: query::Function::Procedure(p),
                        ..
                    },
                alias,
                ..
            } => {
                let name = r.function_label(p.oid).ok()?;
                let alias = quote(String::from_utf8(alias.to_vec()).ok()?);
                Driver::Function(if name == alias {
                    name
                } else {
                    format!("{name} {alias}")
                })
            }
            _ => Driver::Table(Range::new(outer)?),
        };
        let mut arms = Vec::new();
        for b in branches {
            let branch = &b.query;
            let [entry] = branch.relations.as_slice() else {
                return None;
            };
            let (range, distinct) = match entry {
                RangeTableEntry::Derived { query: sub, .. }
                    if sub.options.distinct
                        && sub.options.distinct_on == 0
                        && sub.filter.is_empty()
                        && branch.filter.is_empty()
                        && branch
                            .projection
                            .iter()
                            .all(|item| matches!(item.expression, Expr::OuterColumn { .. })) =>
                {
                    let [table] = sub.relations.as_slice() else {
                        return None;
                    };
                    let [key] = sub.projection.as_slice() else {
                        return None;
                    };
                    if !matches!(key.expression, Expr::Column(ColumnRef::Column(_))) {
                        return None;
                    }
                    let alias = quote(String::from_utf8(entry.visible_name().to_vec()).ok()?);
                    let field = r.plan_term(None, sub, &key.expression, false).ok()?;
                    (Range::new(table)?, Some((alias, field)))
                }
                _ => {
                    let range = Range::new(entry)?;
                    if !names.insert(range.alias.clone()) {
                        return None;
                    }
                    (range, None)
                }
            };
            let filters = branch
                .filter
                .iter()
                .map(|p| {
                    r.plan_term(
                        Some(q),
                        branch,
                        &Expr::Predicate(Box::new(p.clone())),
                        false,
                    )
                    .ok()
                })
                .collect::<Option<_>>()?;
            arms.push(Arm {
                range,
                filters,
                distinct,
            });
        }
        // Pulled-up members acquire names before unflattened subqueries.
        for arm in arms.iter_mut().filter(|a| a.distinct.is_some()) {
            let name = arm.range.alias.clone();
            let mut i = 0;
            while !names.insert(arm.range.alias.clone()) {
                i += 1;
                arm.range.alias = format!("{name}_{i}");
            }
        }
        Some(Self { driver, arms })
    }

    pub(in crate::session::explain::relational) fn render(
        self,
        access: &Access<'_>,
        node: &Node,
    ) -> Option<Vec<String>> {
        let (outer, inner, cond) = nested(node)?;
        if !cond.lateral
            || !matches!(cond.output, JoinOutput::Matches)
            || !cond.predicates.is_empty()
            || cond.reuse != InnerReuse::Scan
        {
            return None;
        }
        let driver = match self.driver {
            Driver::Table(range) => range.path(access, outer, false)?,
            Driver::Function(f) if matches!(outer, Node::FunctionScan { .. }) => {
                format!("Function Scan on {f}")
            }
            _ => return None,
        };
        let Node::Append { children } = project(inner) else {
            return None;
        };
        if children.len() != self.arms.len() {
            return None;
        }
        let mut append = vec!["Append".to_string()];
        for (arm, child_node) in self.arms.into_iter().zip(children) {
            let mut n = project(child_node);
            if !arm.filters.is_empty() {
                let Node::Filter { input, predicates } = n else {
                    return None;
                };
                if predicates.len() != arm.filters.len() {
                    return None;
                }
                n = input;
            }
            if let Node::BindOuter { input } = n {
                n = input
            }
            let mut lines = if let Some((alias, field)) = arm.distinct {
                let Node::Aggregate {
                    input,
                    keys,
                    sets,
                    input_layout,
                    expressions,
                    hashed,
                    ..
                } = n
                else {
                    return None;
                };
                if !*hashed && !plan::hash_group_keys(sets, input_layout, expressions) {
                    return None;
                }
                let Node::BindOuter { input: scan } = project(input) else {
                    return None;
                };
                if keys.len() != 1 {
                    return None;
                }
                let mut group = vec![
                    "HashAggregate".into(),
                    format!("  Group Key: {}.{field}", quote(arm.range.alias.clone())),
                ];
                child(&mut group, vec![arm.range.path(access, scan, false)?]);
                scope::wrap(&format!("Subquery Scan on {alias}"), group)
            } else {
                vec![arm.range.path(access, n, false)?]
            };
            if !arm.filters.is_empty() {
                lines.push(format!("  Filter: {}", arm.filters.join(" AND ")))
            }
            child(&mut append, lines);
        }
        Some(scope::join("Nested Loop", None, vec![driver], append))
    }
}
