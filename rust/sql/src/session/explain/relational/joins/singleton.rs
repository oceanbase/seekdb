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

//! Explain constant rows retained at a LATERAL or null-extension boundary.
use super::*;
use executor::plan::ProjectionItem as Item;
use scalar::PhysicalExprKind as Kind;

pub(in crate::session::explain) enum Labels {
    Limited,
    Empty,
    Correlated {
        range: Range,
        field: String,
        ty: String,
    },
}

pub(super) fn items(node: &Node) -> Option<(&Node, &[Item])> {
    let Node::Projection {
        input,
        expressions: Projection::Expressions { items, .. },
    } = node
    else {
        return None;
    };
    Some((input, items))
}

fn literal(item: &Item) -> Option<String> {
    let Item::Constant(v) = item else { return None };
    Some(v.as_i64().ok()??.to_string())
}

// Read a single projected key through prefix projections introduced
// by a derived range. Use the type of the physical cast for typed NULL.
fn projected_key(r: catalog::Resolver<'_, '_>, mut node: &Node) -> Option<String> {
    while let Node::Projection {
        input,
        expressions: Projection::Prefix(1),
    } = node
    {
        node = input;
    }
    let (Node::OneRow, [item]) = items(node)? else {
        return None;
    };
    if let Item::Compute { expr, .. } = item {
        let Kind::Convert { input } = expr.kind() else {
            return None;
        };
        if matches!(input.kind(), Kind::Constant(v) if v.is_null()) {
            return Some(format!(
                "NULL::{}",
                r.format_type(expr.result_type().oid(), None).ok()?
            ));
        }
    }
    literal(item)
}

pub(in crate::session::explain) fn full_pair(
    r: catalog::Resolver<'_, '_>,
    root: &Node,
) -> Option<Vec<String>> {
    let Node::Join {
        outer,
        inner: Inner::Query(right),
        method:
            JoinMethod::HashPairs {
                keys,
                build_left: false,
                widths: (1, 1),
            },
        condition,
    } = project(root)
    else {
        return None;
    };
    if condition.left_nulls.is_none()
        || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
        || condition.predicates.len() != 1
        || !condition.on_probes.is_empty()
        || !matches!(keys.as_slice(), [(a,b)] if a.0 == 0 && b.0 == 0)
    {
        return None;
    }
    let a = projected_key(r, outer)?;
    let b = projected_key(r, &right.root)?;
    Some(scope::join(
        "Hash Full Join",
        Some(format!("  Hash Cond: (({a}) = ({b}))")),
        result(&[]),
        scope::wrap("Hash", result(&[])),
    ))
}

// The comparison executes once because its entire input is OneRow.
pub(in crate::session::explain) fn comparison(node: &Node, verbose: bool) -> Option<Vec<String>> {
    let (Node::Filter { input, predicates }, targets) = items(node)? else {
        return None;
    };
    if !matches!(**input, Node::OneRow) {
        return None;
    }
    let [predicate] = predicates.as_slice() else {
        return None;
    };
    let Kind::Call {
        function,
        arguments,
        ..
    } = predicate.kind()
    else {
        return None;
    };
    let [a, b] = arguments.as_ref() else {
        return None;
    };
    let number = |expr: &scalar::PhysicalExpr| {
        let Kind::Constant(value) = expr.kind() else {
            return None;
        };
        value.as_i64().ok()?
    };
    let mut lines = if verbose {
        result(&targets.iter().map(literal).collect::<Option<Vec<_>>>()?)
    } else {
        result(&[])
    };
    lines.push(format!(
        "  One-Time Filter: ({} {} {})",
        number(a)?,
        function.comparison()?.symbol(),
        number(b)?
    ));
    Some(lines)
}

// Follow constant slots through each projection of the singleton prefix.
// In a correlated arm the same row is the input of BindOuter.
fn fixed_row(node: &Node) -> Option<Vec<i64>> {
    if matches!(node, Node::OneRow) {
        return Some(Vec::new());
    }
    let (input, projection) = items(node)?;
    let base = fixed_row(input)?;
    projection
        .iter()
        .map(|item| match item {
            Item::Forward(slot) => base.get(slot.0).copied(),
            Item::Constant(v) => v.as_i64().ok()?,
            _ => None,
        })
        .collect()
}

pub(in crate::session::explain) fn lateral_append(node: &Node) -> Option<Vec<String>> {
    let (outer, Node::Append { children }, condition) = nested(project(node))? else {
        return None;
    };
    if !condition.lateral
        || !matches!(condition.output, JoinOutput::Matches)
        || !condition.predicates.is_empty()
        || condition.parent_width != 0
    {
        return None;
    }
    let row = fixed_row(outer)?;
    let mut append = vec!["Append".to_owned()];
    for arm in children {
        let mut lines = result(&[]);
        let mut input = project(arm);
        if let Node::Filter {
            input: scan,
            predicates,
        } = input
        {
            let [predicate] = predicates.as_slice() else {
                return None;
            };
            let Kind::Truth(test) = predicate.kind() else {
                return None;
            };
            let value = match test.kind() {
                Kind::Input(slot) => format!("({})", *row.get(slot.0)? != 0),
                Kind::Constant(v) => (v.as_i64().ok()?? != 0).to_string(),
                _ => return None,
            };
            lines.push(format!("  One-Time Filter: {value}"));
            input = scan;
        }
        let Node::BindOuter { input } = input else {
            return None;
        };
        if !matches!(**input, Node::OneRow) {
            return None;
        }
        child(&mut append, lines);
    }
    let mut lines = vec!["Nested Loop".to_owned()];
    child(&mut lines, result(&[]));
    child(&mut lines, append);
    Some(lines)
}

fn pair(node: &Node) -> Option<(Vec<String>, Vec<String>)> {
    let (input, projection) = items(node)?;
    let (Node::OneRow, base) = items(input)? else {
        return None;
    };
    let values = base.iter().map(literal).collect::<Option<Vec<_>>>()?;
    let output = projection
        .iter()
        .map(|item| match item {
            Item::Forward(i) => Some(format!("({})", values.get(i.0)?)),
            _ => literal(item),
        })
        .collect::<Option<Vec<_>>>()?;
    Some((values, output))
}

fn result(fields: &[String]) -> Vec<String> {
    let mut rows = vec!["Result".to_owned()];
    if !fields.is_empty() {
        rows.push(format!("  Output: {}", fields.join(", ")));
    }
    rows
}

pub(super) fn nested(
    node: &Node,
) -> Option<(
    &Node,
    &Node,
    &plan::JoinCondition<super::super::BindingId, sql_types::Oid>,
)> {
    let Node::Join {
        outer,
        inner: Inner::Query(q),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    } = node
    else {
        return None;
    };
    Some((outer, &q.root, condition))
}

impl Labels {
    pub(in super::super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
    ) -> Option<Self> {
        if !q.filter.is_empty()
            || !q.order.is_empty()
            || q.grouping.is_some()
            || !q.subqueries.is_empty()
        {
            return None;
        }
        let singleton = |e: &RangeTableEntry<'_>| {
            let RangeTableEntry::Derived { query, .. } = e else {
                return false;
            };
            query.relations.is_empty()
                && query
                    .projection
                    .iter()
                    .all(|t| matches!(t.expression, Expr::SignedInteger { .. }))
        };
        let empty_input = |e: &RangeTableEntry<'_>| {
            let RangeTableEntry::Derived { query, .. } = e else {
                return false;
            };
            let [RangeTableEntry::Derived { query: empty, .. }] = query.relations.as_slice() else {
                return false;
            };
            matches!(
                empty.filter.as_slice(),
                [query::Predicate::Truth(Expr::Boolean(false))]
            )
        };
        match q.relations.as_slice() {
            [a, b, RangeTableEntry::Derived {
                query: tail,
                lateral: true,
                ..
            }] if singleton(a)
                && singleton(b)
                && tail.limit.is_some()
                && tail.relations.is_empty() =>
            {
                Some(Self::Limited)
            }
            [RangeTableEntry::Derived { query: values, .. }, RangeTableEntry::Derived { query: rhs, .. }]
                if values.options.values_list
                    && rhs.relations.len() == 2
                    && singleton(&rhs.relations[1])
                    && empty_input(&rhs.relations[0]) =>
            {
                Some(Self::Empty)
            }
            [prefix @ .., RangeTableEntry::Derived {
                query: inner,
                lateral: true,
                ..
            }, RangeTableEntry::Derived {
                query: tail,
                lateral: true,
                ..
            }] if !prefix.is_empty()
                && prefix.iter().all(singleton)
                && tail.relations.is_empty() =>
            {
                let [table] = inner.relations.as_slice() else {
                    return None;
                };
                let [_, field] = inner.projection.as_slice() else {
                    return None;
                };
                let [target] = tail.projection.as_slice() else {
                    return None;
                };
                let ty = target.expression.try_return_type()?;
                Some(Self::Correlated {
                    range: Range::new(table)?,
                    field: resolver
                        .plan_term(None, inner, &field.expression, true)
                        .ok()?,
                    ty: resolver.format_type(ty.oid(), None).ok()?,
                })
            }
            _ => None,
        }
    }

    pub(in super::super) fn render(self, access: &Access<'_>, root: &Node) -> Option<Vec<String>> {
        let (outer, inner, c) = nested(project(root))?;
        match self {
            Self::Limited if c.lateral && c.output == JoinOutput::Matches => {
                let (base, mut output) = pair(outer)?;
                let Node::Limit {
                    input,
                    count,
                    offset: 0,
                } = inner
                else {
                    return None;
                };
                let (Node::BindOuter { input }, forward) = items(input)? else {
                    return None;
                };
                if !matches!(&**input, Node::OneRow) {
                    return None;
                }
                let fields = forward
                    .iter()
                    .map(|item| {
                        let Item::Forward(i) = item else { return None };
                        output.get(i.0).cloned()
                    })
                    .collect::<Option<Vec<_>>>()?;
                let limited = fields.iter().map(|s| format!("({s})")).collect::<Vec<_>>();
                output.extend(limited.iter().cloned());
                if !matches!(root,Node::Projection{expressions:Projection::Prefix(n),..} if *n==output.len())
                {
                    return None;
                }
                let mut lines = vec![
                    "Nested Loop".into(),
                    format!("  Output: {}", output.join(", ")),
                ];
                child(&mut lines, result(&base));
                let mut limit = vec![
                    "Limit".to_string(),
                    format!("  Output: {}", limited.join(", ")),
                ];
                if *count == 0 {
                    return None;
                }
                child(&mut limit, result(&fields));
                child(&mut lines, limit);
                Some(lines)
            }
            Self::Empty
                if c.reuse == InnerReuse::Empty
                    && matches!(c.output, JoinOutput::PreserveLeft { .. }) =>
            {
                let Node::Values { rows } = outer else {
                    return None;
                };
                let fields = (1..=rows.first()?.len())
                    .map(|i| format!(r#""*VALUES*".column{i}"#))
                    .collect::<Vec<_>>()
                    .join(", ");
                let Node::Projection {
                    input,
                    expressions: Projection::Prefix(n),
                } = inner
                else {
                    return None;
                };
                let (base, forward) = items(input)?;
                let (input, constants) = items(base)?;
                let Node::Filter { input, .. } = project(input) else {
                    return None;
                };
                if !matches!(&**input, Node::OneRow) {
                    return None;
                }
                let output = forward
                    .get(..*n)?
                    .iter()
                    .map(|item| {
                        let Item::Forward(i) = item else { return None };
                        literal(constants.get(i.0)?)
                    })
                    .collect::<Option<Vec<_>>>()?;
                let shown = output
                    .iter()
                    .map(|s| format!("({s})"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let mut lines = vec![
                    "Nested Loop Left Join".into(),
                    format!("  Output: {fields}, {shown}"),
                    "  Join Filter: false".into(),
                ];
                child(
                    &mut lines,
                    vec![
                        r#"Values Scan on "*VALUES*""#.into(),
                        format!("  Output: {fields}"),
                    ],
                );
                let mut empty = result(&output);
                empty.push("  One-Time Filter: false".into());
                child(&mut lines, empty);
                Some(lines)
            }
            Self::Correlated { range, field, ty }
                if matches!(c.output, JoinOutput::PreserveLeft { .. }) =>
            {
                let (Node::OneRow, first) = items(outer)? else {
                    return None;
                };
                let (join, tail, rhs) = nested(inner)?;
                let (pair_node, scan, lhs) = nested(join)?;
                if !lhs.lateral
                    || !rhs.lateral
                    || !lhs.predicates.is_empty()
                    || !rhs.predicates.is_empty()
                {
                    return None;
                }
                let (base, prefix) = pair(pair_node)?;
                let (Node::BindOuter { input }, [Item::Compute { expr, .. }, Item::Forward(_)]) =
                    items(scan)?
                else {
                    return None;
                };
                let Kind::FirstNonNull { inputs, .. } = expr.kind() else {
                    return None;
                };
                let [value, default] = &inputs[..] else {
                    return None;
                };
                let Kind::Constant(other) = default.kind() else {
                    return None;
                };
                let text = format!(
                    "COALESCE({}, {})",
                    prefix.get(value.input_slot()?.0)?,
                    other.as_i64().ok()??
                );
                let (_, [Item::Forward(i)]) = items(root)? else {
                    return None;
                };
                if i.0 != first.len() + prefix.len() {
                    return None;
                }
                let (Node::BindOuter { input: tail_input }, [item]) = items(tail)? else {
                    return None;
                };
                if !matches!(&**tail_input, Node::OneRow) {
                    return None;
                }
                let null = match item {
                    Item::Constant(value) => value,
                    Item::Compute { expr, .. } => {
                        let Kind::Convert { input } = expr.kind() else {
                            return None;
                        };
                        let Kind::Constant(value) = input.kind() else {
                            return None;
                        };
                        value
                    }
                    _ => return None,
                };
                if !null.is_null() {
                    return None;
                }
                let mut body = vec![
                    "Nested Loop".to_owned(),
                    format!("  Output: {field}, ({text})"),
                ];
                child(&mut body, result(&base));
                child(
                    &mut body,
                    vec![
                        range.path(access, input, true)?,
                        format!("  Output: {field}, {text}"),
                    ],
                );
                let output = format!("  Output: ({text})");
                let mut branch = vec!["Nested Loop".to_owned(), output.clone()];
                child(&mut branch, body);
                child(&mut branch, result(&[format!("NULL::{ty}")]));
                let mut lines = vec!["Nested Loop Left Join".to_owned(), output];
                child(&mut lines, result(&[]));
                child(&mut lines, branch);
                Some(lines)
            }
            _ => None,
        }
    }
}

/// The empty-inner executor path only takes the child's layout. Preserve
/// the aliases of the scans it replaced, including those below a join.
pub(in crate::session::explain) struct Skipped {
    driver: Option<Range>,
    inputs: Vec<String>,
}

impl Skipped {
    pub(in super::super) fn capture(q: &Query<'_>) -> Option<Self> {
        if !q.filter.is_empty() || !q.order.is_empty() || q.grouping.is_some() {
            return None;
        }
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
            [query::Predicate::Truth(Expr::Boolean(false))]
        ) {
            return None;
        }
        if let [first @ RangeTableEntry::Table(_), _, _, ..] = q.relations.as_slice() {
            let Source::Join { left, right, .. } = q.sources.single_root()? else {
                return None;
            };
            if !matches!(q.sources.get(*left)?,Source::Table(i) if i.0==0)
                || !matches!(q.sources.get(*right)?, Source::Join { .. })
            {
                return None;
            }
            let mut inputs = vec![];
            super::empty::relations(q, &mut inputs)?;
            inputs.remove(0);
            return Some(Self {
                driver: Some(Range::new(first)?),
                inputs,
            });
        }
        let [RangeTableEntry::Derived { query: left, .. }, RangeTableEntry::Derived {
            query: right,
            lateral: false,
            ..
        }] = q.relations.as_slice()
        else {
            return None;
        };
        if !left.relations.is_empty()
            || right.relations.is_empty()
            || right.limit.is_some()
            || right.grouping.is_some()
            || right.set.is_some()
        {
            return None;
        }
        let inputs = right
            .relations
            .iter()
            .map(|e| Some(super::super::quote(Range::new(e)?.alias)))
            .collect::<Option<_>>()?;
        Some(Self {
            driver: None,
            inputs,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (outer, inner, condition) = nested(node)?;
        let driver = match self.driver {
            None if matches!(project(outer), Node::OneRow) => "Result".into(),
            Some(r) => r.path(access, outer, false)?,
            _ => return None,
        };
        if condition.reuse != InnerReuse::Empty
            || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || condition.left_nulls.is_some()
        {
            return None;
        }
        let mut n = project(inner);
        while let Node::Filter { input, .. } = n {
            n = project(input);
        }
        let op = match n {
            Node::Scan { .. } if self.inputs.len() == 1 => "Scan",
            // A proven-empty branch may already have been reduced to a
            // false gate. Its original pulled-up ranges still describe it.
            Node::OneRow if self.inputs.len() > 1 && matches!(project(inner),Node::Filter{..}) => "Join",
            Node::Join { .. } | Node::IndexNestedLoopJoin(_) if self.inputs.len() > 1 => "Join",
            _ => return None,
        };
        let mut rows = vec![
            "Nested Loop Left Join".into(),
            "  Join Filter: false".into(),
        ];
        child(&mut rows, vec![driver]);
        child(
            &mut rows,
            vec![
                "Result".into(),
                format!("  Replaces: {op} on {}", self.inputs.join(", ")),
                "  One-Time Filter: false".into(),
            ],
        );
        Some(rows)
    }
}

pub(in crate::session::explain) struct OuterValues {
    range: Range,
    output: Vec<String>,
    values: Vec<String>,
}

impl OuterValues {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [entry] = q.relations.as_slice() else {
            return None;
        };
        if q.subqueries.is_empty()
            || !q.filter.is_empty()
            || !q.order.is_empty()
            || q.grouping.is_some()
        {
            return None;
        }
        let mut values = Vec::new();
        let mut output = Vec::new();
        for target in &q.projection {
            match &target.expression {
                e @ Expr::Column(_) => output.push(r.plan_term(None, q, e, true).ok()?),
                Expr::Subquery {
                    index,
                    kind: query::SubqueryKind::Scalar,
                    ..
                } => {
                    let sub = q.subqueries.get(*index)?;
                    let [item] = sub.projection.as_slice() else {
                        return None;
                    };
                    if !sub.relations.is_empty()
                        || !matches!(item.expression, Expr::OuterColumn { levels: 1, .. })
                    {
                        return None;
                    }
                    values.push(r.plan_term(Some(q), sub, &item.expression, true).ok()?);
                    output.push(format!("(SubPlan expr_{})", values.len()));
                }
                _ => return None,
            }
        }
        Some(Self {
            range: Range::new(entry)?,
            output,
            values,
        })
    }
    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::ScalarApply { outer, probes } = node else {
            return None;
        };
        if probes.len() != self.values.len() {
            return None;
        }
        let mut lines = vec![
            self.range.path(access, outer, true)?,
            format!("  Output: {}", self.output.join(", ")),
        ];
        for (i, (value, probe)) in self.values.into_iter().zip(probes).enumerate() {
            let (Node::BindOuter { input }, [Item::Forward(_)]) = items(&probe.input)? else {
                return None;
            };
            if !matches!(**input, Node::OneRow)
                || probe.independent
                || !matches!(probe.kind, plan::ProbeKind::Scalar)
            {
                return None;
            }
            lines.push(format!("  SubPlan expr_{}", i + 1));
            lines.push("    ->  Result".into());
            lines.push(format!("          Output: {value}"));
        }
        Some(lines)
    }
}

pub(in crate::session::explain) fn filtered_product(
    node: &Node,
    verbose: bool,
) -> Option<Vec<String>> {
    let (pair, right, c) = nested(project(node))?;
    if c.lateral
        || !matches!(c.output, JoinOutput::PreserveLeft { .. })
        || !c.on_probes.is_empty()
        || c.predicates.len() < 2
    {
        return None;
    }
    let (left, middle, cross) = nested(pair)?;
    if cross.lateral || cross.output != JoinOutput::Matches || !cross.predicates.is_empty() {
        return None;
    }
    let fields = |n: &Node| {
        Some(fixed_row(n)?.into_iter().map(|i| i.to_string()).collect::<Vec<_>>())
    };
    let (a, b, d) = (fields(left)?, fields(middle)?, fields(right)?);
    if !matches!(node,Node::Projection{expressions: Projection::Prefix(n), ..} if *n==a.len()+b.len()+d.len()) {
        return None;
    }
    let labels = a
        .iter()
        .chain(&b)
        .chain(&d)
        .map(|s| format!("({s})"))
        .collect::<Vec<_>>();
    let tests = c
        .predicates
        .iter()
        .map(|p| {
            let Kind::Call {
                function,
                arguments,
                ..
            } = p.kind()
            else {
                return None;
            };
            let [x, y] = arguments.as_ref() else {
                return None;
            };
            Some(format!(
                "({} {} {})",
                labels.get(x.input_slot()?.0)?,
                function.comparison()?.symbol(),
                labels.get(y.input_slot()?.0)?
            ))
        })
        .collect::<Option<Vec<_>>>()?;
    let mut lines = vec!["Nested Loop Left Join".into()];
    let mut first = vec!["Nested Loop".into()];
    if verbose {
        lines.push(format!("  Output: {}", labels.join(", ")));
        first.push(format!(
            "  Output: {}",
            labels[..a.len() + b.len()].join(", ")
        ));
    }
    lines.push(format!("  Join Filter: ({})", tests.join(" AND ")));
    child(&mut first, result(if verbose { &a } else { &[] }));
    child(&mut first, result(if verbose { &b } else { &[] }));
    child(&mut lines, first);
    child(&mut lines, result(if verbose { &d } else { &[] }));
    Some(lines)
}
