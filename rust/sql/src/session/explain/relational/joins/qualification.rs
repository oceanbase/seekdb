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

//! Track projected lateral fields and distinguish parent scan restrictions
//! from the local equality used to build a hash table.
use super::super::quote;
use super::*;
use parameterized::{scan, scan_fields};
use query::Predicate;
use singleton::items;

pub(in crate::session::explain) struct Labels {
    driver: Range,
    first: Range,
    path: Path,
    fields: Vec<String>,
    output: String,
}
enum Path {
    Single {
        filter: String,
        record_key: Option<String>,
    },
    Product {
        second: Range,
        key: String,
    },
    Hash {
        second: Range,
        key: String,
        filter: String,
    },
}

fn output(fields: &[String]) -> String {
    format!("  Output: {}", fields.join(", "))
}
fn node(name: &str, output: String, left: Vec<String>, right: Vec<String>) -> Vec<String> {
    scope::join(name, Some(output), left, right)
}

fn hash(output: String, key: &str, left: Vec<String>, right: Vec<String>) -> Option<Vec<String>> {
    let mut build = vec!["Hash".into(), right.get(1)?.clone()];
    child(&mut build, right);
    let mut lines = vec![
        "Hash Left Join".to_owned(),
        output,
        format!("  Hash Cond: {key}"),
    ];
    child(&mut lines, left);
    child(&mut lines, build);
    Some(lines)
}

fn filtered(node: &Node) -> Option<&Node> {
    let Node::Filter { input, predicates } = node else {
        return None;
    };
    let Node::BindOuter { input } = input.as_ref() else {
        return None;
    };
    (predicates.len() == 1 && matches!(**input, Node::Scan { .. })).then_some(input)
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, RangeTableEntry::Derived {
            query: b,
            lateral: true,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        if [q, b].iter().any(|s| {
            !s.order.is_empty()
                || s.options.distinct
                || s.grouping.is_some()
                || s.limit.is_some()
                || s.set.is_some()
        }) || !q.filter.is_empty()
        {
            return None;
        }
        let driver = Range::new(a)?;
        let first = Range::new(b.relations.first()?)?;
        let fields = b
            .projection
            .iter()
            .map(|t| r.plan_term(Some(q), b, &t.expression, true).ok())
            .collect::<Option<Vec<_>>>()?;
        let labels = [
            vec![],
            fields
                .iter()
                .zip(&b.projection)
                .map(|(name, t)| {
                    if matches!(t.expression, Expr::Column(_)) {
                        name.clone()
                    } else {
                        format!("({name})")
                    }
                })
                .collect(),
        ];
        let targets = q
            .projection
            .iter()
            .map(|t| r.input_plan_term(q, &labels, &t.expression).ok())
            .collect::<Option<Vec<_>>>()?;
        let term = |p: &Predicate| {
            r.plan_term(Some(q), b, &Expr::Predicate(Box::new(p.clone())), true)
                .ok()
        };
        let path = match (b.relations.as_slice(), b.filter.as_slice()) {
            ([_], [p]) => {
                let Source::Join {
                    kind: JoinKind::Left,
                    conditions,
                    ..
                } = q.sources.single_root()?
                else {
                    return None;
                };
                if !matches!(
                    conditions.as_slice(),
                    [Predicate::Truth(Expr::Boolean(true))] | []
                ) {
                    return None;
                }
                let whole = b.projection.iter().any(|t| {
                    matches!(&t.expression, Expr::Coalesce{operands,..}
                        if operands.iter().any(|e|matches!(e,Expr::Call{function:query::Function::WholeRow(_,1),..})))
                });
                if !whole
                    && !b
                        .projection
                        .iter()
                        .all(|p| matches!(p.expression, Expr::Column(_)))
                {
                    return None;
                }
                Path::Single {
                    filter: term(p)?,
                    record_key: if whole {
                        let Predicate::Compare { left, right, .. } = p else {
                            return None;
                        };
                        let local = [left, right]
                            .into_iter()
                            .find(|e| matches!(e, Expr::Column(_)))?;
                        Some(r.plan_term(Some(q), b, local, true).ok()?)
                    } else {
                        None
                    },
                }
            }
            ([_, c], []) => {
                let second = Range::new(c)?;
                let Source::Join {
                    kind, conditions, ..
                } = b.sources.single_root()?
                else {
                    return None;
                };
                match (kind, conditions.as_slice()) {
                    (JoinKind::Inner, []) => {
                        let Source::Join {
                            kind: JoinKind::Left,
                            conditions,
                            ..
                        } = q.sources.single_root()?
                        else {
                            return None;
                        };
                        let [key] = conditions.as_slice() else {
                            return None;
                        };
                        Path::Product {
                            second,
                            key: r
                                .input_plan_term(
                                    q,
                                    &labels,
                                    &Expr::Predicate(Box::new(key.clone())),
                                )
                                .ok()?,
                        }
                    }
                    (JoinKind::Left, [one, two]) if q.sources.roots.len() == 2 => {
                        let outer =
                            |p: &Predicate| Expr::Predicate(Box::new(p.clone())).references_outer();
                        if outer(one) == outer(two) {
                            return None;
                        }
                        let (key, filter) = if outer(one) { (two, one) } else { (one, two) };
                        Path::Hash {
                            second,
                            key: term(key)?,
                            filter: term(filter)?,
                        }
                    }
                    _ => return None,
                }
            }
            _ => return None,
        };
        Some(Self {
            driver,
            first,
            path,
            fields,
            output: output(&targets),
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, root: &Node) -> Option<Vec<String>> {
        let Node::Join {
            outer,
            inner: Inner::Query(plan),
            condition,
            method,
        } = root
        else {
            return None;
        };
        let (input, projection) = items(&plan.root)?;
        if projection.len() != self.fields.len()
            || !condition.on_probes.is_empty()
            || condition.left_nulls.is_some()
        {
            return None;
        }
        let mut driver = scan(&self.driver, access, outer)?;
        let nested = matches!(method, JoinMethod::NestedLoop { probe: None })
            && condition.lateral
            && condition
                .predicates
                .iter()
                .all(|p| parameterized::always_true(p));
        let left = matches!(condition.output, JoinOutput::PreserveLeft { .. });
        let (name, side) = match self.path {
            Path::Single { filter, record_key } if left => {
                if record_key.is_none()
                    && matches!(
                        method,
                        JoinMethod::HashPairs {
                            build_left: false,
                            ..
                        }
                    )
                    && condition.predicates.len() == 1
                    && !condition.lateral
                {
                    let mut build = scan(&self.first, access, input)?;
                    build[1] = output(&self.fields);
                    return hash(self.output, &filter, driver, build);
                }
                if !nested {
                    return None;
                }
                let mut source = scan(&self.first, access, filtered(input)?)?;
                if let Some(key) = record_key {
                    driver[1].push_str(&format!(", {}.*", quote(self.driver.alias)));
                    source[1] = format!("  Output: {key}, {}", self.fields.join(", "));
                }
                source.push(format!("  Filter: {filter}"));
                ("Nested Loop Left Join", source)
            }
            Path::Product { second, key } if left && nested => {
                let Node::Join {
                    outer,
                    inner: Inner::Table(table),
                    method: JoinMethod::NestedLoop { probe: None },
                    condition: c,
                } = input
                else {
                    return None;
                };
                if !c.predicates.is_empty() || c.output != JoinOutput::Matches {
                    return None;
                }
                let mut first = scan(&self.first, access, filtered(outer)?)?;
                first.push(format!("  Filter: {key}"));
                let mut last = vec![
                    second.scan(access, table, true)?,
                    format!("  Output: {}", scan_fields(&second, access, table)?),
                ];
                if c.reuse == InnerReuse::Materialize {
                    last = scope::wrap("Materialize", last);
                }
                (
                    "Nested Loop Left Join",
                    node("Nested Loop", output(&self.fields), first, last),
                )
            }
            Path::Hash {
                second,
                key,
                filter,
            } if !left && nested => {
                let Node::BindOuter { input } = input else {
                    return None;
                };
                let Node::Join {
                    outer,
                    inner: Inner::Query(build),
                    method: JoinMethod::Hash { .. },
                    condition: c,
                } = input.as_ref()
                else {
                    return None;
                };
                if c.predicates.len() != 1 || !matches!(c.output, JoinOutput::PreserveLeft { .. }) {
                    return None;
                }
                let first = scan(&self.first, access, outer)?;
                let mut last = scan(&second, access, filtered(project(&build.root))?)?;
                last.push(format!("  Filter: {filter}"));
                (
                    "Nested Loop",
                    hash(output(&self.fields), &key, first, last)?,
                )
            }
            _ => return None,
        };
        Some(node(name, self.output, driver, side))
    }
}
