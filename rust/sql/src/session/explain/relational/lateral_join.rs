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

//! Label slots carried across a nullable join and the projection above
//! it. An expression already evaluated below a join is a single output.
use super::*;
use executor::plan::{JoinMethod, JoinOutput};
use query::{ColumnIdentity, ColumnRef, Var};
use std::collections::BTreeMap;

struct Equality(String, String);
impl Equality {
    fn label(&self, reverse: bool) -> String {
        let (a, b) = if reverse {
            (&self.1, &self.0)
        } else {
            (&self.0, &self.1)
        };
        format!("({a} = {b})")
    }
}

pub(in crate::session::explain) struct Labels {
    ranges: Vec<Range>,
    scan: Vec<Vec<String>>,
    parent: Equality,
    child: Equality,
    prefix: Option<(Equality, String)>,
    output: Vec<Option<String>>,
    expr: String,
    inputs: Vec<String>,
    computed: bool,
    verbose: bool,
}

fn unproject(mut node: &Node) -> &Node {
    while let Node::Projection { input, .. } = node {
        node = input
    }
    node
}

fn unique(names: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut fields = Vec::new();
    for name in names {
        if !fields.contains(&name) {
            fields.push(name)
        }
    }
    fields
}

impl Labels {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        if !(3..=4).contains(&q.relations.len())
            || !q.filter.is_empty()
            || q.order.is_empty()
            || !verbose
        {
            return None;
        }
        let last = q.relations.len() - 1;
        let RangeTableEntry::Derived {
            lateral: true,
            query: sub,
            ..
        } = q.relations.last()?
        else {
            return None;
        };
        let Source::Join {
            kind: query::JoinKind::Left,
            right,
            conditions: upper,
            ..
        } = q.sources.single_root()?
        else {
            return None;
        };
        let Source::Join {
            left,
            conditions: lower,
            ..
        } = q.sources.get(*right)?
        else {
            return None;
        };
        let mut ranges = vec![];
        for relation in &q.relations {
            ranges.push(match relation {
                RangeTableEntry::Derived { query, .. } if query.relations.len() == 1 => {
                    Range::new(&query.relations[0])?
                }
                e => Range::new(e)?,
            })
        }
        let mut scans = vec![BTreeMap::new(); last + 1];
        let mut remember = |i: usize, scope: &Query<'_>, var: &Var| {
            let name = resolver
                .plan_term(
                    None,
                    scope,
                    &Expr::Column(ColumnRef::Column(var.clone())),
                    true,
                )
                .ok()?;
            scans.get_mut(i)?.insert(var.catalog_id()?.0, name.clone());
            Some(name)
        };
        let mut column = |expr: &Expr| {
            let Expr::Column(ColumnRef::Column(v)) = expr else {
                return None;
            };
            let i = v.relation.0;
            match q.relations.get(i)? {
                RangeTableEntry::Derived { query, .. } => {
                    let ColumnIdentity::Output(index) = v.identity else {
                        return None;
                    };
                    let Expr::Column(ColumnRef::Column(source)) =
                        &query.projection.get(index.0)?.expression
                    else {
                        return None;
                    };
                    remember(i, query, source)
                }
                _ => remember(i, q, v),
            }
        };
        let mut equality = |predicates: &[Predicate]| {
            let [Predicate::Compare {
                left,
                right,
                operator,
                ..
            }] = predicates
            else {
                return None;
            };
            if operator.operation() != Some(query::Comparison::Eq) {
                return None;
            }
            Some(Equality(column(left)?, column(right)?))
        };
        let parent = equality(upper)?;
        let child = equality(lower)?;
        let prefix = if last == 3 {
            let Source::Join { conditions, .. } = q.sources.get(*left)? else {
                return None;
            };
            let RangeTableEntry::Derived { query, .. } = &q.relations[2] else {
                return None;
            };
            let projected = resolver
                .plan_term(None, query, &query.projection.first()?.expression, true)
                .ok()?;
            Some((equality(conditions)?, projected))
        } else {
            None
        };
        let mut output = vec![];
        for target in &q.projection {
            let expr = &target.expression;
            if matches!(expr,Expr::Column(ColumnRef::Column(v)) if v.relation.0==last && v.identity==ColumnIdentity::Output(query::OutputOrdinal(0)))
            {
                output.push(None)
            } else {
                output.push(Some(column(expr)?))
            }
        }
        if !output.iter().any(Option::is_none) {
            return None;
        }
        let head = &sub.projection.first()?.expression;
        let expr = match head {
            Expr::OuterColumn { levels: 1, value } => resolver
                .expanded_plan_term(q, &Expr::Column(value.clone()), true)
                .ok()?,
            _ => resolver.plan_term(Some(q), sub, head, true).ok()?,
        };
        let mut inputs = vec![];
        head.clone().substitute_columns(&mut |var, levels| {
            if levels == 0 {
                remember(last, sub, &var);
            } else if levels == 1 && var.catalog_id().is_some() {
                if let Some(label) = remember(var.relation.0, q, &var) {
                    inputs.push(label)
                }
            }
            None
        });
        let scan = scans
            .into_iter()
            .map(|s| s.into_values().collect())
            .collect();
        Some(Self {
            ranges,
            scan,
            parent,
            child,
            prefix,
            output,
            expr,
            inputs,
            computed: matches!(head, Expr::Call { .. }),
            verbose,
        })
    }

    fn emit_scan(
        &self,
        access: &Access<'_>,
        tree: &mut Tree,
        node: &Node,
        i: usize,
        hash: bool,
    ) -> Option<()> {
        let columns = &self.scan[i];
        if hash {
            tree.node("Hash", columns)
        }
        tree.node(
            &self.ranges[i].scan(access, base(node)?, self.verbose)?,
            columns,
        );
        Some(())
    }

    fn emit_prefix(&self, access: &Access<'_>, tree: &mut Tree, node: &Node) -> Option<()> {
        let Some((eq, expr)) = &self.prefix else {
            return self.emit_scan(access, tree, node, 1, false);
        };
        let Node::Join {
            outer,
            inner: Inner::Query(child),
            method: JoinMethod::Hash { .. },
            condition,
        } = node
        else {
            return None;
        };
        if !matches!(condition.output, JoinOutput::PreserveLeft { .. }) {
            return None;
        }
        tree.node("Hash Left Join", &[self.child.0.clone(), self.expr.clone()]);
        tree.attr("Hash Cond", &eq.label(false));
        let sibling = tree.pad.len();
        self.emit_scan(access, tree, outer, 1, false)?;
        tree.pad.truncate(sibling);
        tree.node("Hash", &[eq.1.clone(), self.expr.clone()]);
        tree.node(
            &self.ranges[2].scan(access, base(&child.root)?, self.verbose)?,
            &[eq.1.clone(), expr.clone()],
        );
        Some(())
    }

    pub(super) fn render(&self, access: &Access<'_>, root: &Node) -> Option<Vec<String>> {
        let Node::Sort {
            input,
            keys,
            presorted: 0,
            ..
        } = root
        else {
            return None;
        };
        let Node::Join {
            outer,
            inner: Inner::Query(inner),
            method,
            condition,
        } = unproject(input)
        else {
            return None;
        };
        let reversed = match method {
            JoinMethod::HashPairs {
                build_left: true, ..
            } => true,
            JoinMethod::Hash { .. } => false,
            _ => return None,
        };
        if !matches!(condition.output, JoinOutput::PreserveLeft { .. }) {
            return None;
        }
        let lower = if reversed { &inner.root } else { &**outer };
        let Node::Join {
            outer: left,
            inner: Inner::Query(right),
            condition,
            method,
        } = lower
        else {
            return None;
        };
        let lateral = condition.lateral;
        let last = self.ranges.len() - 1;
        let labels = |wrapped: bool| {
            self.output
                .iter()
                .map(|field| {
                    field.clone().unwrap_or_else(|| {
                        if wrapped {
                            format!("({})", self.expr)
                        } else {
                            self.expr.clone()
                        }
                    })
                })
                .collect::<Vec<_>>()
        };
        let mut tree = Tree {
            lines: vec![],
            pad: String::new(),
            verbose: self.verbose,
        };
        let targets = labels(lateral || self.computed);
        tree.node("Sort", &targets);
        tree.attr("Sort Key", &ordered::Labels::keys(&targets, keys)?);
        tree.node(
            if reversed {
                "Hash Right Join"
            } else {
                "Hash Left Join"
            },
            &labels(lateral),
        );
        let (top, bottom) = if reversed {
            (&self.parent, &self.child)
        } else {
            (&self.child, &self.parent)
        };
        tree.attr("Hash Cond", &top.label(reversed));
        let sibling = tree.pad.len();
        if !reversed {
            if !matches!(method, JoinMethod::Hash { .. })
                || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            {
                return None;
            }
            let cols = unique(
                self.output
                    .iter()
                    .flatten()
                    .cloned()
                    .chain(self.inputs.clone())
                    .chain([top.0.clone()]),
            );
            tree.node("Hash Left Join", &cols);
            tree.attr("Hash Cond", &bottom.label(false));
            let next = tree.pad.len();
            self.emit_scan(access, &mut tree, left, 0, false)?;
            tree.pad.truncate(next);
            self.emit_scan(access, &mut tree, &right.root, 1, true)?;
            tree.pad.truncate(sibling);
            self.emit_scan(access, &mut tree, &inner.root, last, true)?;
        } else {
            let nested = self.prefix.is_some();
            let output = if nested {
                if lateral {
                    unique(
                        self.scan[last]
                            .iter()
                            .cloned()
                            .chain([format!("({})", self.expr)]),
                    )
                } else {
                    labels(false)
                }
            } else if lateral {
                vec![top.1.clone(), format!("({})", self.expr)]
            } else {
                unique(self.inputs.iter().cloned().chain([top.1.clone()]))
            };
            match (method, condition.output) {
                (JoinMethod::Hash { .. }, JoinOutput::Matches) => {
                    tree.node("Hash Join", &output);
                    tree.attr("Hash Cond", &bottom.label(false));
                }
                (JoinMethod::NestedLoop { .. }, JoinOutput::Matches) if lateral => {
                    tree.node("Nested Loop", &output);
                    tree.attr("Join Filter", &bottom.label(false));
                }
                (JoinMethod::NestedLoop { .. }, JoinOutput::PreserveLeft { .. }) if lateral => {
                    tree.node("Nested Loop Left Join", &output)
                }
                _ => return None,
            }
            let next = tree.pad.len();
            self.emit_prefix(access, &mut tree, left)?;
            tree.pad.truncate(next);
            if lateral {
                let node = unproject(&right.root);
                let (source, filter) = match node {
                    Node::Filter { input, predicates } if predicates.len() == 1 => (&**input, true),
                    _ => (node, false),
                };
                let Node::BindOuter { input } = source else {
                    return None;
                };
                let columns = unique(self.scan[last].iter().cloned().chain([self.expr.clone()]));
                tree.node(
                    &self.ranges[last].scan(access, base(input)?, self.verbose)?,
                    &columns,
                );
                if filter {
                    tree.attr("Filter", &bottom.label(false));
                }
            } else {
                self.emit_scan(access, &mut tree, &right.root, last, true)?;
            }
            tree.pad.truncate(sibling);
            self.emit_scan(access, &mut tree, outer, 0, true)?;
        }
        Some(tree.lines)
    }
}
