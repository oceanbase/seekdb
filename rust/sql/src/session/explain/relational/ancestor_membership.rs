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

//! Nested member tests backed by a scalar array probe. The hash lives
//! for an invocation of the enclosing scan and is refreshed on rescan.
use super::{
    plan, quote, Access, Expr, Node, Predicate, Query, Range, RangeTableEntry, ScanAccess, Tree,
};
use scalar::{PhysicalExpr, PhysicalExprKind as Kind};
use sql_types::postgres::builtins::procedure;

pub(in crate::session::explain) struct Labels {
    outer: Range,
    inner: Range,
    shape: Shape,
}
enum Shape {
    Scalar {
        sort: String,
        columns: [String; 2],
    },
    Lateral {
        fields: Vec<String>,
        filters: Vec<String>,
        key: String,
        subject: String,
        extra: Vec<String>,
        source: Range,
        value: String,
        restriction: String,
    },
}

fn strip(mut node: &Node) -> &Node {
    while let Node::Projection { input, .. } = node {
        node = input
    }
    node
}

fn membership(expr: &PhysicalExpr) -> Option<(&PhysicalExpr, scalar::InputSlot)> {
    match expr.kind() {
        Kind::Truth(e) => membership(e),
        Kind::ArrayAccess {
            array,
            key,
            membership: true,
            ..
        } => Some((key, array.input_slot()?)),
        _ => None,
    }
}

fn hashed(subject: &str) -> String {
    format!("(ANY ({subject} = (hashed SubPlan any_1).col1))")
}

impl Labels {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        if q.grouping.is_some() || !q.having.is_empty() || q.limit.is_some() {
            return None;
        }
        match q.relations.as_slice() {
            [outer] if !verbose && q.filter.is_empty() => {
                let [block] = q.subqueries.as_slice() else {
                    return None;
                };
                let [inner] = block.relations.as_slice() else {
                    return None;
                };
                let [sub] = block.subqueries.as_slice() else {
                    return None;
                };
                if !sub.relations.is_empty() || !sub.filter.is_empty() {
                    return None;
                }
                let [Predicate::Compare {
                    left,
                    right,
                    operator,
                    ..
                }, Predicate::Compare { left: fixed, .. }] = block.filter.as_slice()
                else {
                    return None;
                };
                if operator.operation() != Some(query::Comparison::Eq) {
                    return None;
                }
                let other = if fixed == left {
                    right
                } else if fixed == right {
                    left
                } else {
                    return None;
                };
                let term = |expr| resolver.plan_term(Some(q), block, expr, false).ok();
                let columns = [term(fixed)?, term(other)?];
                let [key] = q.order.as_slice() else {
                    return None;
                };
                let index = optimizer::key_output(&q.projection, &key.expression)?;
                let sort = resolver
                    .plan_term(None, q, &q.projection.get(index)?.expression, true)
                    .ok()?;
                Some(Self {
                    outer: Range::new(outer)?,
                    inner: Range::new(inner)?,
                    shape: Shape::Scalar { sort, columns },
                })
            }
            [outer, RangeTableEntry::Derived {
                lateral: true,
                query: block,
                ..
            }] if verbose && q.order.is_empty() => {
                let [target] = q.projection.as_slice() else {
                    return None;
                };
                let Expr::Aggregate(aggregate) = &target.expression else {
                    return None;
                };
                if aggregate.function?.oid != procedure::SUM_INT4
                    || aggregate.distinct
                    || aggregate.filter.is_some()
                    || !aggregate.order.is_empty()
                {
                    return None;
                }
                let [Expr::Call {
                    function,
                    operands,
                    return_type,
                    ..
                }] = aggregate.arguments.as_slice()
                else {
                    return None;
                };
                let [Expr::Column(query::ColumnRef::Column(v))] = operands.as_ref() else {
                    return None;
                };
                if !matches!(
                    function,
                    query::Function::Cast | query::Function::CatalogCast { .. }
                ) && !matches!(function, query::Function::Procedure(p) if p.oid == procedure::INT4_FROM_BOOL)
                {
                    return None;
                }
                if return_type.oid() != sql_types::Oid::INT4
                    || v.column_type.sql_type.oid() != sql_types::Oid::BOOL
                    || v.relation.0 != 1
                    || v.identity != query::ColumnIdentity::Output(query::OutputOrdinal(0))
                {
                    return None;
                }
                let [inner] = block.relations.as_slice() else {
                    return None;
                };
                let [sub] = block.subqueries.as_slice() else {
                    return None;
                };
                let [entry] = sub.relations.as_slice() else {
                    return None;
                };
                let [item] = sub.projection.as_slice() else {
                    return None;
                };
                let source = Range::new(entry)?;
                let (value, restriction) = resolver
                    .scan_terms(
                        &[q, block],
                        sub,
                        &item.expression,
                        Some(&quote(source.alias.clone())),
                        &[],
                    )
                    .ok()?;
                let [condition] = block.filter.as_slice() else {
                    return None;
                };
                let term = |e| resolver.plan_term(Some(q), block, e, true).ok();
                let condition = Expr::Predicate(Box::new(condition.clone()));
                let key = term(&condition)?;
                let (first, remaining) = block.projection.split_first()?;
                let Expr::Predicate(p) = &first.expression else {
                    return None;
                };
                let Predicate::Compare {
                    left,
                    operator,
                    right: Expr::Quantified { any: true, .. },
                    ..
                } = &**p
                else {
                    return None;
                };
                if operator.operation() != Some(query::Comparison::Eq) {
                    return None;
                }
                let subject = term(left)?;
                let extra = remaining
                    .iter()
                    .map(|t| term(&t.expression))
                    .collect::<Option<_>>()?;
                let filters = q
                    .filter
                    .iter()
                    .map(|p| super::predicate_label(resolver, q, p, true))
                    .collect::<Option<_>>()?;
                let fields = resolver.plan_attributes(outer.named_table()?.id).ok()?;
                Some(Self {
                    outer: Range::new(outer)?,
                    inner: Range::new(inner)?,
                    shape: Shape::Lateral {
                        fields,
                        filters,
                        key,
                        subject,
                        extra,
                        source,
                        value,
                        restriction,
                    },
                })
            }
            _ => None,
        }
    }

    pub(super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let mut tree = Tree {
            lines: vec![],
            pad: String::new(),
            verbose: false,
        };
        match self.shape {
            Shape::Scalar { sort, columns } => {
                let Node::Sort { input, keys, .. } = node else {
                    return None;
                };
                let [key] = keys.as_slice() else { return None };
                let Node::ScalarApply { outer, probes } = strip(input) else {
                    return None;
                };
                let [plan::ScalarProbe {
                    kind: plan::ProbeKind::Scalar,
                    input: scalar,
                    independent: false,
                }] = probes.as_slice()
                else {
                    return None;
                };
                let Node::Aggregate {
                    input, keys, sets, ..
                } = scalar
                else {
                    return None;
                };
                if !keys.is_empty() || !sets.is_empty() {
                    return None;
                }
                let Node::Filter { input, predicates } = strip(input) else {
                    return None;
                };
                let Node::ScalarApply {
                    outer: inner,
                    probes,
                } = &**input
                else {
                    return None;
                };
                let [plan::ScalarProbe {
                    kind: plan::ProbeKind::Array(_),
                    input: array,
                    independent: true,
                }] = probes.as_slice()
                else {
                    return None;
                };
                if !matches!(strip(array),Node::BindOuter{input} if matches!(&**input,Node::OneRow))
                {
                    return None;
                }
                let Node::BindOuter { input: scan } = &**inner else {
                    return None;
                };
                let mut terms = Vec::new();
                let mut shared = None;
                if predicates.len() != columns.len() {
                    return None;
                }
                for (p, col) in predicates.iter().zip(columns) {
                    let Kind::Call { arguments, .. } = p.kind() else {
                        return None;
                    };
                    let [_, cast] = arguments.as_ref() else {
                        return None;
                    };
                    let Kind::Call {
                        function,
                        arguments,
                        ..
                    } = cast.kind()
                    else {
                        return None;
                    };
                    if function.oid() != procedure::INT4_FROM_BOOL {
                        return None;
                    }
                    let [test] = arguments.as_ref() else {
                        return None;
                    };
                    let (subject, slot) = membership(test)?;
                    if *shared.get_or_insert(slot) != slot {
                        return None;
                    }
                    let Kind::Constant(value) = subject.kind() else {
                        return None;
                    };
                    let value = hashed(&value.as_i64().ok()??.to_string());
                    terms.push(format!("({col} = ({value})::integer)"));
                }
                tree.node("Sort", &[]);
                let mut names = vec![String::new(); key.slot.0 + 1];
                names[key.slot.0] = sort;
                tree.attr(
                    "Sort Key",
                    &super::ordered::Labels::keys(&names, std::slice::from_ref(key))?,
                );
                tree.node(&self.outer.path(access, outer, false)?, &[]);
                tree.lines.push(format!("{}  SubPlan expr_1", tree.pad));
                tree.pad.push_str("  ");
                tree.node("Aggregate", &[]);
                tree.node(&self.inner.path(access, scan, false)?, &[]);
                tree.filter("Filter", &terms);
                tree.lines.push(format!("{}  SubPlan any_1", tree.pad));
                tree.pad.push_str("  ");
                tree.node("Result", &[]);
            }
            Shape::Lateral {
                fields,
                filters,
                key,
                subject,
                extra,
                source,
                value,
                restriction,
            } => {
                let Node::Aggregate {
                    input, keys, sets, ..
                } = node
                else {
                    return None;
                };
                if !keys.is_empty() || !sets.is_empty() {
                    return None;
                }
                let Node::Join {
                    outer,
                    inner: plan::Inner::Query(child),
                    condition,
                    method: plan::JoinMethod::NestedLoop { .. },
                } = strip(input)
                else {
                    return None;
                };
                if !condition.lateral
                    || !condition.predicates.is_empty()
                    || condition.output != plan::JoinOutput::Matches
                {
                    return None;
                }
                let outer = match &**outer {
                    Node::Filter { input, predicates } if predicates.len() == filters.len() => {
                        input
                    }
                    scan if filters.is_empty() => scan,
                    _ => return None,
                };
                let Node::Projection {
                    input,
                    expressions: plan::Projection::Expressions { items, .. },
                } = &child.root
                else {
                    return None;
                };
                let plan::ProjectionItem::Compute { expr, .. } = items.first()? else {
                    return None;
                };
                membership(expr)?;
                let Node::Filter { input, predicates } = &**input else {
                    return None;
                };
                if predicates.len() != 1 {
                    return None;
                }
                let Node::ScalarApply {
                    outer: inner,
                    probes,
                } = &**input
                else {
                    return None;
                };
                let Node::BindOuter { input: scan } = &**inner else {
                    return None;
                };
                if !matches!(
                    &**scan,
                    Node::Scan {
                        access: ScanAccess::Secondary {
                            key: plan::IndexSearch::Outer { .. },
                            ..
                        },
                        ..
                    }
                ) {
                    return None;
                }
                let [plan::ScalarProbe {
                    kind: plan::ProbeKind::Array(_),
                    input: array,
                    independent: true,
                }] = probes.as_slice()
                else {
                    return None;
                };
                let Node::Filter { input, .. } = strip(array) else {
                    return None;
                };
                let Node::BindOuter { input: rhs } = &**input else {
                    return None;
                };
                let any = hashed(&subject);
                tree.verbose = true;
                tree.node("Aggregate", &[format!("sum((({any}))::integer)")]);
                tree.node("Nested Loop", &[format!("({any})")]);
                let alias = quote(self.outer.alias.clone());
                let output = fields
                    .iter()
                    .map(|s| format!("{alias}.{s}"))
                    .collect::<Vec<_>>();
                tree.node(&self.outer.path(access, outer, true)?, &output);
                tree.filter("Filter", &filters);
                tree.pad.truncate(tree.pad.len() - 6);
                let mut output = vec![any];
                output.extend(extra);
                tree.node(&self.inner.path(access, scan, true)?, &output);
                tree.attr("Index Cond", &key);
                tree.lines.push(format!("{}  SubPlan any_1", tree.pad));
                tree.pad.push_str("  ");
                tree.node(&source.path(access, rhs, true)?, &[value]);
                tree.attr("Filter", &restriction);
            }
        }
        Some(tree.lines)
    }
}
