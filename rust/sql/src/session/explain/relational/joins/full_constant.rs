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

//! Explain single-value join groups. A restriction on the output of a
//! lower outer join must stay above that join's null extension.
use super::*;
use executor::plan::{IndexSearch, ScanAccess};
use query::Predicate;

fn point(node: &Node) -> bool {
    matches!(
        node,
        Node::Scan {
            access: ScanAccess::Secondary {
                key: IndexSearch::Point(_),
                ..
            },
            ..
        }
    )
}

pub(in super::super) struct Labels {
    root: Branch,
    targets: Vec<String>,
    ordinary: Option<Box<super::Labels>>,
}

enum Leaf {
    Table(Range),
    Values(String),
    Joined(Box<Tree>),
}

enum Branch {
    Filter(Leaf, String),
    Pair {
        left: Box<Branch>,
        right: Box<Branch>,
        full: bool,
        gate: Option<String>,
    },
}

struct Inputs<'a, 's, 'p> {
    r: catalog::Resolver<'s, 'p>,
    q: &'a Query<'a>,
    outputs: Vec<Vec<String>>,
    qualified: Vec<Vec<String>>,
    leaves: Vec<Option<Leaf>>,
    constant: String,
}

fn values_name(i: usize) -> String {
    if i == 0 {
        r#""*VALUES*""#.into()
    } else {
        format!(r#""*VALUES*_{i}""#)
    }
}

impl<'a, 's, 'p> Inputs<'a, 's, 'p> {
    fn new(r: catalog::Resolver<'s, 'p>, q: &'a Query<'a>, constant: String) -> Option<Self> {
        let mut out = Self {
            r,
            q,
            constant,
            outputs: vec![],
            qualified: vec![],
            leaves: vec![],
        };
        let mut values = 0;
        for e in &q.relations {
            let mut local = vec![];
            let mut qualified = vec![];
            let leaf = if let RangeTableEntry::Derived { query, .. } = e {
                let (leaf, source) = if query.options.values_list {
                    (Leaf::Values(values_name(values)), None)
                } else {
                    let [entry] = query.relations.as_slice() else {
                        return None;
                    };
                    if matches!(entry,RangeTableEntry::Derived{query,..} if query.options.values_list)
                    {
                        (Leaf::Values(values_name(values)), Some(entry))
                    } else {
                        (Leaf::Table(Range::new(entry)?), Some(entry))
                    }
                };
                let alias = values_name(values);
                if matches!(leaf, Leaf::Values(_)) {
                    values += 1;
                }
                if let Some(source) = source {
                    let (fields, names) =
                        if let RangeTableEntry::Derived { query: inner, .. } = source {
                            let fields = (1..=inner.projection.len())
                                .map(|i| format!("column{i}"))
                                .collect::<Vec<_>>();
                            let names = fields
                                .iter()
                                .map(|f| format!("{alias}.{f}"))
                                .collect::<Vec<_>>();
                            (vec![fields], vec![names])
                        } else {
                            (vec![], vec![])
                        };
                    for p in &query.projection {
                        let expr = &p.expression;
                        local.push(if fields.is_empty() {
                            r.plan_term(None, query, expr, false).ok()?
                        } else {
                            r.input_plan_term(query, &fields, expr).ok()?
                        });
                        let label = r.input_plan_term(query, &names, expr).ok()?;
                        qualified.push(if matches!(expr, Expr::Column(_)) {
                            label
                        } else {
                            format!("({label})")
                        });
                    }
                } else {
                    for i in 1..=query.projection.len() {
                        local.push(format!("column{i}"));
                        qualified.push(format!("{alias}.column{i}"));
                    }
                }
                leaf
            } else {
                Leaf::Table(Range::new(e)?)
            };
            out.outputs.push(local);
            out.qualified.push(qualified);
            out.leaves.push(Some(leaf));
        }
        Some(out)
    }

    fn branch(&mut self, id: SourceId, key: Option<&Expr>) -> Option<Branch> {
        let source = self.q.sources.get(id)?;
        if let Source::Join {
            left,
            right,
            kind: kind @ (JoinKind::Full | JoinKind::Inner),
            conditions,
            ..
        } = source
        {
            let scalar = |p: &Predicate| {
                matches!(
                    p,
                    Predicate::Compare {
                        left: Expr::Subquery { .. },
                        ..
                    } | Predicate::Compare {
                        right: Expr::Subquery { .. },
                        ..
                    }
                )
            };
            let (p, gate) = match conditions.as_slice() {
                [p] => (p, None),
                [a, b] if *kind == JoinKind::Inner && scalar(a) != scalar(b) => {
                    (if scalar(a) { b } else { a }, Some(self.constant.clone()))
                }
                _ => return None,
            };
            let Predicate::Compare {
                left: x, right: y, ..
            } = p
            else {
                return None;
            };
            let Source::Table(range) = self.q.sources.get(*right)? else {
                return None;
            };
            fn refers(e: &Expr, range: query::RelationIndex) -> bool {
                matches!(e,Expr::Column(ColumnRef::Column(v)) if v.relation==range)
                    || e.any_child(|a| refers(a, range))
            }
            let (x, y) = if refers(x, *range) { (y, x) } else { (x, y) };
            return Some(Branch::Pair {
                left: Box::new(self.branch(*left, Some(x))?),
                right: Box::new(self.branch(*right, Some(y))?),
                full: *kind == JoinKind::Full,
                gate,
            });
        }
        let e = key?;
        let (leaf, expr) = if let Source::Table(range) = source {
            let leaf = self.leaves.get_mut(range.0)?.take()?;
            let name = if self.outputs.get(range.0)?.is_empty() {
                self.r.plan_term(None, self.q, e, false).ok()?
            } else {
                // Subscripts bind tighter than a substituted derived expression.
                if let Expr::Call {
                    function: query::Function::ArrayElement | query::Function::ArraySubscript(_),
                    operands,
                    ..
                } = e
                {
                    if let Some(Expr::Column(ColumnRef::Column(v))) = operands.first() {
                        if let (
                            ColumnIdentity::Output(slot),
                            RangeTableEntry::Derived { query, .. },
                        ) = (v.identity, &self.q.relations[range.0])
                        {
                            if !query.options.values_list
                                && !matches!(
                                    query.projection.get(slot.0)?.expression,
                                    Expr::Column(_)
                                )
                            {
                                let label = self.outputs.get_mut(range.0)?.get_mut(slot.0)?;
                                *label = format!("({label})");
                            }
                        }
                    }
                }
                self.r.input_plan_term(self.q, &self.outputs, e).ok()?
            };
            (leaf, name)
        } else {
            let tree = Tree::capture(self.r, self.q, id)?;
            (
                Leaf::Joined(Box::new(tree)),
                self.r.plan_term(None, self.q, e, true).ok()?,
            )
        };
        Some(Branch::Filter(
            leaf,
            format!("({expr} = {})", self.constant),
        ))
    }
}

// A zero-width, single-row driver controls opening the guarded branch.
// Check both the independent Result and its scalar test before describing it.
fn guarded(node: &Node) -> Option<&Node> {
    let Node::Join {
        outer,
        inner: Inner::Query(plan),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    } = node
    else {
        return None;
    };
    if !condition.predicates.is_empty() || condition.output != JoinOutput::Matches {
        return None;
    }
    let Node::Projection {
        input,
        expressions: Projection::Prefix(0),
    } = outer.as_ref()
    else {
        return None;
    };
    let Node::Filter { input, predicates } = input.as_ref() else {
        return None;
    };
    let Node::ScalarApply { outer, probes } = input.as_ref() else {
        return None;
    };
    let [probe] = probes.as_slice() else {
        return None;
    };
    if predicates.len() != 1
        || !matches!(**outer, Node::OneRow)
        || !probe.independent
        || !matches!(probe.kind, executor::plan::ProbeKind::Scalar)
        || !matches!(project(&probe.input), Node::OneRow)
    {
        return None;
    }
    Some(&plan.root)
}

impl Branch {
    fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        match self {
            Self::Filter(leaf, label) => {
                let Node::Filter { input, predicates } = node else {
                    return None;
                };
                if predicates.len() != 1 {
                    return None;
                }
                let mut rows = match leaf {
                    Leaf::Joined(tree) => tree.render(access, input, &mut vec![])?,
                    Leaf::Table(range) => vec![range.path(access, project(input), false)?],
                    Leaf::Values(name) if matches!(project(input), Node::Values { .. }) => {
                        vec![format!("Values Scan on {name}")]
                    }
                    _ => return None,
                };
                let at = rows
                    .iter()
                    .position(|s| s.starts_with("  ->"))
                    .unwrap_or(rows.len());
                let name = if point(input) { "Index Cond" } else { "Filter" };
                rows.insert(at, format!("  {name}: {label}"));
                Some(rows)
            }
            Self::Pair {
                left,
                right,
                full,
                gate,
            } => {
                let node = if gate.is_some() { guarded(node)? } else { node };
                let Node::Join {
                    outer,
                    inner: Inner::Query(rhs),
                    method,
                    condition,
                } = node
                else {
                    return None;
                };
                if !condition.predicates.is_empty() || !condition.on_probes.is_empty() {
                    return None;
                }
                let name = match (full, method, condition.output, condition.left_nulls) {
                    (
                        true,
                        JoinMethod::ConstantFull { matches: true },
                        JoinOutput::PreserveLeft { .. },
                        Some(_),
                    ) => "Merge Full Join",
                    (false, JoinMethod::NestedLoop { probe: None }, JoinOutput::Matches, None) => {
                        "Nested Loop"
                    }
                    _ => return None,
                };
                let mut lines = vec![name.into()];
                if matches!(&*left, Self::Pair { gate: Some(_), .. }) {
                    lines.extend(["  InitPlan expr_1".into(), "    ->  Result".into()]);
                }
                child(&mut lines, left.render(access, outer)?);
                let mut rows = right.render(access, &rhs.root)?;
                let indexed = matches!(&rhs.root,Node::Filter{input,..} if point(input));
                if full && !indexed || matches!(condition.reuse, InnerReuse::Materialize) {
                    let mut replay = vec!["Materialize".to_owned()];
                    child(&mut replay, rows);
                    rows = replay;
                }
                child(&mut lines, rows);
                if let Some(value) = gate {
                    let mut result = vec![
                        "Result".into(),
                        format!("  One-Time Filter: ((InitPlan expr_1).col1 = {value})"),
                    ];
                    child(&mut result, lines);
                    return Some(result);
                }
                Some(lines)
            }
        }
    }
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let Source::Join {
            kind: JoinKind::Full,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        let [Predicate::Compare {
            left: Expr::Coalesce { .. } | Expr::Column(ColumnRef::Coalesced { .. }),
            right: value @ Expr::SignedInteger { .. },
            ..
        }] = q.filter.as_slice()
        else {
            return None;
        };
        let mut inputs = Inputs::new(r, q, r.plan_term(None, q, value, false).ok()?)?;
        let targets = if q.order.is_empty() {
            vec![]
        } else {
            q.projection
                .iter()
                .map(|p| r.input_plan_term(q, &inputs.qualified, &p.expression).ok())
                .collect::<Option<_>>()?
        };
        Some(Self {
            root: inputs.branch(q.sources.root_id()?, None)?,
            targets,
            ordinary: super::Labels::capture(r, q).map(Box::new),
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let joined = match node {
            Node::Sort { input, .. } => project(input),
            other => other,
        };
        if !matches!(
            joined,
            Node::Join {
                method: JoinMethod::ConstantFull { matches: true },
                ..
            }
        ) {
            return self.ordinary?.render(access, node);
        }
        if let Node::Sort { keys, input, .. } = node {
            Some(sorted(
                self.root.render(access, project(input))?,
                &ordered::Labels::keys(&self.targets, keys)?,
            ))
        } else {
            self.root.render(access, node)
        }
    }
}

// A local restriction on the preserved table can fix the probe key too.
pub(in crate::session::explain) struct Probe {
    left: Range,
    right: Range,
    filter: String,
    ordinary: Option<Box<super::Labels>>,
}

impl Probe {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [a, b] = q.relations.as_slice() else {
            return None;
        };
        let (
            _,
            1,
            Predicate::Compare {
                left: Expr::Column(_),
                right: Expr::Column(_),
                ..
            },
        ) = optional::split(q, q.sources.root_id()?, JoinKind::Left)?
        else {
            return None;
        };
        let [p @ Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(v)),
            right: Expr::SignedInteger { .. },
            ..
        }] = q.filter.as_slice()
        else {
            return None;
        };
        if v.relation.0 != 0 || !q.order.is_empty() || q.grouping.is_some() {
            return None;
        }
        Some(Self {
            left: Range::new(a)?,
            right: Range::new(b)?,
            filter: r
                .plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), false)
                .ok()?,
            ordinary: super::Labels::capture(r, q).map(Box::new),
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        if let Some(rows) = self.probe(access, node) {
            return Some(rows);
        }
        self.ordinary?.render(access, node)
    }

    fn probe(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (outer, inner, condition) = singleton::nested(node)?;
        let Node::Filter { input, predicates } = outer else {
            return None;
        };
        let Node::Scan {
            table,
            access:
                ScanAccess::Secondary {
                    index,
                    key: IndexSearch::Point(value),
                },
        } = inner
        else {
            return None;
        };
        if !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || condition.left_nulls.is_some()
            || condition.predicates.len() != 1
            || predicates.len() != 1
            || condition.lateral
            || condition.reuse != InnerReuse::Scan
        {
            return None;
        }
        let (_, col) = movable::index(access, table, *index)?;
        let right = vec![
            self.right.path(access, inner, false)?,
            format!("  Index Cond: ({col} = {})", value.as_i64().ok()??),
        ];
        let left = vec![
            self.left.path(access, input, false)?,
            format!("  Filter: {}", self.filter),
        ];
        Some(scope::join("Nested Loop Left Join", None, left, right))
    }
}
