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

//! Track the record produced by a zero-column plan. Its presence marker
//! is an implementation detail, not a user column in the verbose output.
use super::*;
pub(super) mod lateral;
pub(super) mod functions;
use executor::plan::{JoinMethod, JoinOutput, ProbeKind};
use query::{ColumnRef, JoinKind};
use sql_types::postgres::identifier::unique;
use std::collections::BTreeSet;

struct Scan {
    range: Range,
    filters: Vec<String>,
}

impl Scan {
    fn capture(
        resolver: catalog::Resolver<'_, '_>,
        parent: &Query<'_>,
        q: &Query<'_>,
        taken: &mut BTreeSet<String>,
    ) -> Option<Self> {
        let [entry] = q.relations.as_slice() else {
            return None;
        };
        let mut range = Range::new(entry)?;
        range.alias = unique(&range.alias, taken);
        let filters = q
            .filter
            .iter()
            .map(|p| {
                resolver
                    .scan_term(
                        parent,
                        q,
                        &Expr::Predicate(Box::new(p.clone())),
                        &range.alias,
                    )
                    .ok()
            })
            .collect::<Option<_>>()?;
        Some(Self { range, filters })
    }
    fn emit(&self, access: &Access<'_>, tree: &mut Tree, node: &Node) -> Option<()> {
        let node = if let Node::Filter { input, predicates } = node {
            if predicates.len() != self.filters.len() {
                return None;
            }
            input.as_ref()
        } else if self.filters.is_empty() {
            node
        } else {
            return None;
        };
        self.table(access, tree, base(node)?)
    }
    fn table(&self, access: &Access<'_>, tree: &mut Tree, id: &BindingId) -> Option<()> {
        let binding = access.binding(id).ok()?;
        let alias = quote(self.range.alias.clone());
        let columns = binding
            .table
            .codec()
            .columns()
            .iter()
            .filter(|c| c.visibility == catalog_types::ColumnVisibility::Visible)
            .map(|c| {
                Some(format!(
                    "{alias}.{}",
                    quote(String::from_utf8(c.name.clone()).ok()?)
                ))
            })
            .collect::<Option<Vec<_>>>()?;
        drop(binding);
        tree.node(&self.range.scan(access, id, true)?, &columns);
        tree.filter("Filter", &self.filters);
        Some(())
    }
}

enum Input {
    Scan(Scan),
    Join(Box<Input>, Box<Input>),
}

fn strip(mut node: &Node) -> &Node {
    while let Node::Projection { input, .. } = node {
        node = input;
    }
    node
}

impl Input {
    fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        id: query::SourceId,
        taken: &mut BTreeSet<String>,
    ) -> Option<Self> {
        match q.sources.get(id)? {
            Source::Table(i) => {
                let RangeTableEntry::Derived {
                    query: child,
                    lateral: false,
                    ..
                } = q.relations.get(i.0)?
                else {
                    return None;
                };
                if !child.projection.is_empty() {
                    return None;
                }
                Some(Self::Scan(Scan::capture(resolver, q, child, taken)?))
            }
            Source::Join {
                left,
                right,
                conditions,
                ..
            } if conditions
                .iter()
                .all(|p| matches!(p, Predicate::Truth(Expr::Boolean(true)))) =>
            {
                Some(Self::Join(
                    Box::new(Self::capture(resolver, q, *left, taken)?),
                    Box::new(Self::capture(resolver, q, *right, taken)?),
                ))
            }
            _ => None,
        }
    }
    fn emit(
        &self,
        access: &Access<'_>,
        tree: &mut Tree,
        node: &Node,
        output: &[String],
    ) -> Option<()> {
        let node = strip(node);
        match self {
            Self::Scan(scan) => scan.emit(access, tree, node),
            Self::Join(left, right) => {
                let Node::Join {
                    outer,
                    inner: Inner::Query(inner),
                    method: JoinMethod::NestedLoop { probe: None },
                    condition,
                } = node
                else {
                    return None;
                };
                if condition.left_nulls.is_some() || condition.lateral {
                    return None;
                }
                let title = match condition.output {
                    JoinOutput::Matches => "Nested Loop",
                    JoinOutput::PreserveLeft { .. } => "Nested Loop Left Join",
                    _ => return None,
                };
                tree.node(title, output);
                let level = tree.pad.len();
                left.emit(access, tree, outer, &[])?;
                tree.pad.truncate(level);
                right.emit(access, tree, &inner.root, &[])
            }
        }
    }
}

enum Consumer {
    Subplan,
    Function {
        name: String,
        alias: String,
        column: String,
    },
}

fn text_row(e: &Expr, depth: usize) -> bool {
    let Expr::Call {
        function: Function::Cast,
        operands,
        return_type,
        ..
    } = e
    else {
        return false;
    };
    return_type.oid() == sql_types::Oid::TEXT
        && matches!(&**operands,[Expr::Call{function:Function::WholeRow(query::RelationIndex(1),levels),..}] if *levels==depth)
}

pub(in crate::session::explain) struct Labels {
    left: Scan,
    right: Input,
    join: Vec<String>,
    targets: Vec<String>,
    consumer: Consumer,
}

impl Labels {
    pub(super) fn capture(resolver: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [entry, RangeTableEntry::Derived {
            query: child,
            lateral: false,
            ..
        }, rest @ ..] = q.relations.as_slice()
        else {
            return None;
        };
        if !child.projection.is_empty() || !child.filter.is_empty() || !q.filter.is_empty() {
            return None;
        }
        let Source::Join {
            conditions,
            kind: JoinKind::Left,
            ..
        } = q.sources.get(*q.sources.roots.first()?)?
        else {
            return None;
        };
        let join = conditions
            .iter()
            .map(|p| predicate_label(resolver, q, p, true))
            .collect::<Option<_>>()?;
        let left = Scan {
            range: Range::new(entry)?,
            filters: vec![],
        };
        let mut taken = BTreeSet::from([left.range.alias.clone()]);
        let [id] = child.sources.roots.as_slice() else {
            return None;
        };
        let right = Input::capture(resolver, child, *id, &mut taken)?;
        let consumer = match (rest, q.subqueries.as_slice()) {
            ([], [s])
                if s.relations.is_empty()
                    && s.filter.is_empty()
                    && s.projection.len() == 1
                    && text_row(&s.projection[0].expression, 1) =>
            {
                Consumer::Subplan
            }
            (
                [RangeTableEntry::Generator {
                    alias,
                    columns,
                    argument:
                        Expr::Call {
                            function: Function::Procedure(p),
                            operands,
                            ..
                        },
                    ordinality: false,
                    ..
                }],
                [],
            ) if matches!(&**operands,[arg] if text_row(arg,0)) && columns.len() == 1 => {
                let name = resolver.function_label(p.oid).ok()?;
                let alias = quote(String::from_utf8(alias.to_vec()).ok()?);
                let column = format!(
                    "{alias}.{}",
                    quote(String::from_utf8(columns[0].clone()).ok()?)
                );
                Consumer::Function {
                    name,
                    alias,
                    column,
                }
            }
            _ => return None,
        };
        let targets = q
            .projection
            .iter()
            .map(|p| match &p.expression {
                Expr::Subquery { index: 0, .. } => Some("(SubPlan expr_1)".to_string()),
                Expr::Column(ColumnRef::Column(var)) if var.relation.0 == 2 => {
                    let Consumer::Function { column, .. } = &consumer else {
                        return None;
                    };
                    Some(column.clone())
                }
                expr => resolver.plan_term(None, q, expr, true).ok(),
            })
            .collect::<Option<_>>()?;
        Some(Self {
            left,
            right,
            join,
            targets,
            consumer,
        })
    }

    pub(super) fn render(self, access: &Access<'_>, root: &Node) -> Option<Vec<String>> {
        let mut tree = Tree {
            lines: vec![],
            pad: String::new(),
            verbose: true,
        };
        let mut node = strip(root);
        if let Node::Sort { keys, input, .. } = node {
            let outputs = self
                .targets
                .iter()
                .map(|s| {
                    if s.starts_with("(SubPlan ") {
                        format!("({s})")
                    } else {
                        s.clone()
                    }
                })
                .collect::<Vec<_>>();
            tree.node("Sort", &outputs);
            tree.attr("Sort Key", &ordered::Labels::keys(&outputs, keys)?);
            node = strip(input);
        }
        let function = match (&self.consumer, node) {
            (Consumer::Subplan, Node::ScalarApply { outer, probes }) => {
                let [probe] = probes.as_slice() else {
                    return None;
                };
                if !matches!(probe.kind, ProbeKind::Scalar)
                    || !matches!(strip(&probe.input), Node::BindOuter{input} if matches!(**input,Node::OneRow))
                {
                    return None;
                }
                node = strip(outer);
                None
            }
            (
                Consumer::Function {
                    name,
                    alias,
                    column,
                },
                Node::Join {
                    outer,
                    inner: Inner::Query(inner),
                    method: JoinMethod::NestedLoop { probe: None },
                    condition,
                },
            ) if matches!(condition.output, JoinOutput::Matches)
                && matches!(inner.root, Node::FunctionScan { .. }) =>
            {
                tree.node("Nested Loop", &self.targets);
                node = strip(outer);
                Some((tree.pad.len(), name, alias, column))
            }
            _ => return None,
        };
        let Node::Join {
            outer,
            inner: Inner::Query(inner),
            method: JoinMethod::NestedLoop { probe: None },
            condition,
        } = node
        else {
            return None;
        };
        if condition.lateral
            || condition.left_nulls.is_some()
            || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || condition.predicates.len() != self.join.len()
            || condition.reuse == InnerReuse::Empty
        {
            return None;
        }
        let record = "'()'::record";
        let stored = format!("({record})");
        let mut outputs = self.targets;
        if let Some((_, _, _, column)) = function {
            outputs.retain(|s| s != column);
            outputs.push(stored.clone());
        }
        tree.node("Nested Loop Left Join", &outputs);
        tree.filter("Join Filter", &self.join);
        let level = tree.pad.len();
        self.left.emit(access, &mut tree, outer)?;
        tree.pad.truncate(level);
        // prepare() buffers an independent Inner::Query before rescanning.
        tree.node("Materialize", std::slice::from_ref(&stored));
        self.right
            .emit(access, &mut tree, &inner.root, &[record.into()])?;
        let cast = format!("({stored})::text");
        if let Some((pad, name, alias, column)) = function {
            tree.pad.truncate(pad);
            let schema = if name.contains('.') {
                ""
            } else {
                "pg_catalog."
            };
            tree.node(
                &format!("Function Scan on {schema}{name} {alias}"),
                std::slice::from_ref(column),
            );
            tree.attr("Function Call", &format!("{name}({cast})"));
        } else {
            tree.pad.truncate(level);
            tree.lines.push(format!("{}  SubPlan expr_1", tree.pad));
            tree.pad.push_str("  ");
            tree.node("Result", &[cast]);
        }
        Some(tree.lines)
    }
}
