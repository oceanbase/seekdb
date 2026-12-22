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

//! Preserve the difference between a three-valued membership test and
//! a two-valued anti join. The selected physical method decides the node.
use super::*;
use executor::plan::{JoinMethod, JoinOutput};
use query::Comparison;

pub(in crate::session::explain) struct Labels {
    correlated_output: bool,
    order: Option<Comparison>,
    computed: [Option<String>; 2],
    sides: [Range; 2],
    keys: [Vec<String>; 2],
    filters: [Vec<String>; 2],
}
fn and(terms: &[String]) -> String {
    if terms.len() == 1 {
        terms[0].clone()
    } else {
        format!("({})", terms.join(" AND "))
    }
}
impl Labels {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        child: &Query<'_>,
        left: Range,
        right: Range,
    ) -> Option<Self> {
        let mut outer = Vec::new();
        let mut keys = Vec::new();
        let mut inlined = false;
        let filter = |q: &Query<'_>, p: &Predicate| {
            resolver
                .plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), false)
                .ok()
        };
        let mut order = None;
        let mut computed = [None, None];
        for p in &q.filter {
            let p = if let Predicate::Not(Expr::Predicate(test)) = p {
                let Predicate::Compare { operator, left: Expr::Row(_), right: Expr::Quantified {any:true,..}, .. } = &**test
                    else { return None };
                order = Some(codegen::key_comparison(*operator)?);
                test.as_ref()
            } else { p };
            if let Predicate::Compare {
                left,
                operator,
                right: Expr::Quantified { any, .. },
                ..
            } = p
            {
                if let query::ComparisonOperator::UserComparison(oid) = operator {
                    if !*any || !keys.is_empty() { return None; }
                    let [column] = child.projection.as_slice() else { return None };
                    let function = resolver.comparison_function(*oid).ok()?;
                    let terms = function.text_probe_keys(left, &column.expression)?;
                    inlined = true;
                    for (term, _) in terms {
                        keys.push(resolver.plan_term(None, q, &term, false).ok()?);
                    }
                    continue;
                }
                if !keys.is_empty()
                    || codegen::key_comparison(*operator)
                        != Some(order.unwrap_or(if *any { Comparison::Eq } else { Comparison::Ne }))
                {
                    return None;
                }
                if matches!(left, Expr::Coalesce { .. }) {
                    computed[0] = Some(resolver.plan_term(None, q, left, true).ok()?);
                }
                let items = match left {
                    Expr::Row(items) => items.as_slice(),
                    other => std::slice::from_ref(other),
                };
                for item in items {
                    keys.push(
                        integer(item).or_else(|| resolver.plan_term(None, q, item, false).ok())?,
                    );
                }
            } else {
                outer.push(filter(q, p)?);
            }
        }
        if keys.is_empty() || (!inlined && keys.len() != child.projection.len()) {
            return None;
        }
        if let [column] = child.projection.as_slice() {
            if matches!(&column.expression, Expr::Coalesce { .. }) {
                computed[1] = Some(resolver.plan_term(None, child, &column.expression, true).ok()?);
            }
        }
        let columns = child
            .projection
            .iter()
            .map(|item| {
                resolver
                    .plan_term(Some(q), child, &item.expression, false)
                    .ok()
            })
            .collect::<Option<_>>()?;
        let inner = child
            .filter
            .iter()
            .map(|p| filter(child, p))
            .collect::<Option<_>>()?;
        Some(Self {
            order,
            computed,
            correlated_output: child.projection.iter().any(|t| t.expression.references_outer()),
            sides: [left, right],
            keys: [keys, columns],
            filters: [outer, inner],
        })
    }

    pub(super) fn render(mut self, access: &Access<'_>, mut node: &Node) -> Option<Vec<String>> {
        if let Node::Filter { input, predicates } = node {
            if let Node::ScalarApply { outer, probes } = &**input {
                use scalar::PhysicalExprKind as Kind;
                let [predicate] = predicates.as_slice() else { return None };
                let (test, negated) = match predicate.kind() {
                    Kind::Truth(term) => (term, false),
                    Kind::Not(term) => (term, true),
                    _ => return None,
                };
                let Kind::ArrayAccess { array, membership: true, .. } = test.kind() else { return None };
                array.input_slot()?;
                let [probe] = probes.as_slice() else { return None };
                if !probe.independent || !matches!(probe.kind, plan::ProbeKind::Array(_)) { return None; }
                let Node::Projection {
                    input, expressions: plan::Projection::Expressions { items, .. },
                } = &probe.input else { return None };
                let [plan::ProjectionItem::Compute { expr, result_type }] = items.as_slice() else { return None };
                if !matches!(expr.kind(), Kind::SqlCall { .. }) { return None; }
                let Node::BindOuter { input } = &**input else { return None };
                let [key] = self.keys[0].as_slice() else { return None };
                let ty = result_type.oid().display_name();
                let text = format!("(ANY ({key} = ((hashed SubPlan any_1).col1)::{ty}))");
                let filter = if negated { format!("(NOT {text})") } else { text };
                return Some(vec![
                    self.sides[0].path(access, outer, false)?,
                    format!("  Filter: {filter}"),
                    "  SubPlan any_1".into(),
                    format!("    ->  {}", self.sides[1].path(access, input, false)?),
                ]);
            }
        }
        while let Node::Filter { input, .. } = node {
            node = input;
        }
        let [left, right] = &self.sides;
        match node {
            Node::Join {
                outer, inner: Inner::Query(plan),
                method: JoinMethod::HashPairs { keys, build_left: false, .. }, condition,
            } if condition.output == JoinOutput::Matches && keys.len() == 1 => {
                let Node::Filter { input, predicates } = outer.as_ref() else { return None };
                let Node::Aggregate { input: build, keys, hashed: true, .. } = &plan.root else { return None };
                let [x, y] = self.keys[0].as_slice() else { return None };
                let [a, b] = self.keys[1].as_slice() else { return None };
                if a != b || keys.len() != 1 || predicates.len() != 1 { return None; }
                let key = format!("{}.{a}", quote(right.alias.clone()));
                self.filters[0].push(format!("({x} = {y})"));
                Some(vec![
                    "Hash Join".into(),
                    format!("  Hash Cond: ({}.{x} = {key})", quote(left.alias.clone())),
                    format!("  ->  {}", left.path(access, input, false)?),
                    format!("        Filter: {}", and(&self.filters[0])),
                    "  ->  Hash".into(),
                    "        ->  HashAggregate".into(),
                    format!("              Group Key: {key}"),
                    format!("              ->  {}", right.path(access, build, false)?),
                ])
            }
            Node::SubqueryFilter {
                outer, inner: Inner::Table(rhs), predicates,
                test: SubqueryTest::Quantified { text: None, membership: None, any, .. },
            } if self.correlated_output => {
                let [value] = self.keys[0].as_slice() else { return None };
                let test = format!("(ANY ({value} = (SubPlan any_1).col1))");
                self.filters[0].push(if *any {test} else {format!("(NOT {test})")});
                let mut lines = vec![
                    left.scan(access,base(outer)?,false)?,
                    format!("  Filter: {}",and(&self.filters[0])),
                    "  SubPlan any_1".into(),
                    format!("    ->  {}",right.scan(access,rhs,false)?),
                ];
                if !predicates.is_empty() {
                    if self.filters[1].len() != predicates.len() {return None}
                    lines.push(format!("          Filter: {}",and(&self.filters[1])));
                }
                Some(lines)
            }
            Node::SubqueryFilter {
                outer, inner: Inner::Table(rhs),
                test: SubqueryTest::Quantified { text: Some(probe), any: true, .. }, ..
            } if probe.keys.len() == self.keys[0].len() => {
                let hashed = probe.hashed();
                let field = if hashed { "(hashed SubPlan any_1).col1" } else { "(SubPlan any_1).col1" };
                let tests = probe.keys.iter().zip(&self.keys[0]).map(|((_, reversed), key)| {
                    if *reversed { format!("({field} = {key})") } else { format!("({key} = {field})") }
                }).collect::<Vec<_>>();
                self.filters[0].push(format!("(ANY {})", and(&tests)));
                let mut lines = vec![
                    left.scan(access, base(outer)?, false)?,
                    format!("  Filter: {}", and(&self.filters[0])),
                    "  SubPlan any_1".into(),
                ];
                let pad = if hashed { "    " } else {
                    lines.push("    ->  Materialize".into());
                    "          "
                };
                lines.push(format!("{pad}->  {}", right.scan(access, rhs, false)?));
                Some(lines)
            }
            Node::SubqueryFilter {
                outer,
                inner,
                test:
                    SubqueryTest::Quantified {
                        membership: Some(_),
                        any,
                        ..
                    },
                ..
            } => {
                let [value] = self.keys[0].as_slice() else {
                    return None;
                };
                let rhs = inner_path(access, right, inner, "    ")?;
                let test = format!("(ANY ({value} = (hashed SubPlan any_1).col1))");
                self.filters[0].push(if *any { test } else { format!("(NOT {test})") });
                let mut lines = vec![
                    left.scan(access, base(outer)?, false)?,
                    format!("  Filter: {}", and(&self.filters[0])),
                    "  SubPlan any_1".into(),
                ];
                lines.extend(rhs);
                if !self.filters[1].is_empty() {
                    lines.push(format!("          Filter: {}", and(&self.filters[1])));
                }
                Some(lines)
            }
            Node::Join {
                outer,
                inner,
                method,
                condition,
            } if condition.output == JoinOutput::Anti || matches!(condition.output, JoinOutput::Semi | JoinOutput::Matches)
                && condition.left_nulls.is_none() && matches!(method, JoinMethod::Hash { .. }) => {
                let scans = [
                    vec![format!("->  {}", left.scan(access, base(outer)?, false)?)],
                    inner_path(access, right, inner, "")?,
                ];
                let keys = |i: usize| {
                    self.keys[i]
                        .iter()
                        .map(|name| format!("{}.{name}", quote(self.sides[i].alias.clone())))
                        .collect::<Vec<_>>()
                };
                let mut keys = [keys(0), keys(1)];
                for (names, expression) in keys.iter_mut().zip(self.computed) {
                    if let (Some(term), [key]) = (expression, names.as_mut_slice()) { *key = term; }
                }
                let terms = keys[0]
                    .iter()
                    .zip(&keys[1])
                    .map(|(a, b)| format!("({a} = {b})"))
                    .collect::<Vec<_>>();
                let mut lines = Vec::new();
                let scan = |lines: &mut Vec<String>, i: usize, indent: &str| {
                    lines.extend(scans[i].iter().map(|line| format!("{indent}{line}")));
                    if !self.filters[i].is_empty() {
                        lines.push(format!("{indent}      Filter: {}", and(&self.filters[i])));
                    }
                };
                match method {
                    JoinMethod::NestedLoop { probe: None } if condition.reuse == InnerReuse::Materialize => {
                        let op = self.order?.symbol();
                        lines.push("Nested Loop Anti Join".into());
                        lines.push(format!("  Join Filter: (ROW({}) {op} ROW({}))", keys[0].join(", "), keys[1].join(", ")));
                        scan(&mut lines, 0, "  ");
                        lines.push("  ->  Materialize".into());
                        scan(&mut lines, 1, "        ");
                    }
                    JoinMethod::Merge { keys: slots } if slots.len() == terms.len() => {
                        lines.push("Merge Anti Join".into());
                        lines.push(format!("  Merge Cond: {}", and(&terms)));
                        for (i, labels) in keys.iter().enumerate() {
                            lines.push("  ->  Sort".into());
                            lines.push(format!("        Sort Key: {}", labels.join(", ")));
                            scan(&mut lines, i, "        ");
                        }
                    }
                    JoinMethod::Hash { .. } => {
                        let name = match condition.output {
                            JoinOutput::Semi => "Hash Semi Join",
                            JoinOutput::Anti => "Hash Anti Join",
                            JoinOutput::Matches => "Hash Join",
                            _ => return None,
                        };
                        lines.push(name.into());
                        lines.push(format!("  Hash Cond: {}", terms.first()?));
                        if terms.len() > 1 {
                            lines.push(format!("  Join Filter: {}", and(&terms[1..])));
                        }
                        scan(&mut lines, 0, "  ");
                        lines.push("  ->  Hash".into());
                        scan(&mut lines, 1, "        ");
                    }
                    _ => return None,
                }
                Some(lines)
            }
            _ => None,
        }
    }
}

pub(in crate::session::explain) struct OnProbe {
    range: Range,
    outer_filter: bool,
    subject: String,
    minimum: Option<String>,
    local: Option<String>,
    key: Option<String>,
    filters: Vec<String>,
    negated: bool,
}

impl OnProbe {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>, parent: Option<&Query<'_>>, q: &Query<'_>, conditions: &[Predicate],
    ) -> Option<Self> {
        let [Predicate::Compare { left, operator, right: Expr::Quantified { query, any }, .. }] =
            conditions else { return None };
        if codegen::key_comparison(*operator)
            != Some(if *any { Comparison::Eq } else { Comparison::Ne }) {
            return None;
        }
        let Expr::Subquery { index, width: 1, .. } = &**query else { return None };
        let child = q.subqueries.get(*index)?;
        let [entry] = child.relations.as_slice() else { return None };
        let filters = child.filter.iter().map(|predicate| {
            resolver.plan_term(Some(q), child, &Expr::Predicate(Box::new(predicate.clone())), false).ok()
        }).collect::<Option<_>>()?;
        Some(Self {
            range: Range::new(entry)?,
            outer_filter: matches!(child.filter.as_slice(), [Predicate::Compare { left, right, .. }]
                if (left.references_outer() || right.references_outer())
                    && !left.references_local_input() && !right.references_local_input()),
            subject: resolver.plan_term(parent, q, left, true).ok()?,
            minimum: child.projection.first().and_then(|t| {
                let Expr::Aggregate(agg) = &t.expression else { return None };
                if agg.function?.oid != sql_types::postgres::builtins::procedure::MIN_INT4 { return None; }
                Some(quote(String::from_utf8(t.display_name.to_vec()).ok()?))
            }),
            local: resolver.plan_term(parent, q, left, false).ok(),
            key: child.projection.first().and_then(|col|
                resolver.plan_term(None, child, &col.expression, true).ok()),
            filters,
            negated: !any,
        })
    }

    pub(super) fn render_right(
        &self, access: &Access<'_>, side: &Range, node: &Node, pad: &str, lines: &mut Vec<String>,
    ) -> Option<()> {
        let pad = format!("{pad}      ");
        if !self.negated {
            let Node::Projection { input, expressions: plan::Projection::Prefix(_) } = node else { return None };
            if let Some(name) = &self.minimum {
                return self.minimum_path(access, side, input, name, &pad, lines);
            }
            lines.extend(grouped(access, side, &self.range, input, &format!("{pad}->  "), &format!("{pad}    "), &[])?);
            return Some(());
        }
        if !self.filters.is_empty() { return None; }
        match node {
            Node::Join { outer, inner: Inner::Table(table), method: JoinMethod::Hash { .. }, condition }
                if condition.output == JoinOutput::Anti && condition.predicates.len() == 1 => {
                let key = self.key.as_ref()?;
                lines.push(format!("{pad}->  Hash Anti Join"));
                lines.push(format!("{pad}      Hash Cond: ({} = {key})", self.subject));
                lines.push(format!("{pad}      ->  {}", side.path(access, outer, false)?));
                lines.push(format!("{pad}      ->  Hash"));
                lines.push(format!("{pad}            ->  {}", self.range.scan(access, table, false)?));
            }
            Node::SubqueryFilter {
                outer, inner: Inner::Table(table), predicates,
                test: SubqueryTest::Quantified { any: false, membership: Some(_), .. },
            } if predicates.is_empty() => {
                let term = self.local.as_ref()?;
                lines.push(format!("{pad}->  {}", side.path(access, outer, false)?));
                lines.push(format!("{pad}      Filter: (NOT (ANY ({term} = (hashed SubPlan any_1).col1)))"));
                lines.push(format!("{pad}      SubPlan any_1"));
                lines.push(format!("{pad}        ->  {}", self.range.scan(access, table, false)?));
            }
            _ => return None,
        }
        Some(())
    }

    pub(super) fn render(
        &self, access: &Access<'_>, join: &plan::JoinCondition<BindingId, catalog::Oid>,
        subplan: &mut Vec<String>,
    ) -> Option<String> {
        let [probe] = join.on_probes.as_slice() else { return None };
        if !matches!(probe.kind, plan::ProbeKind::Array(_)) { return None; }
        let Node::Projection { input, .. } = &probe.input else { return None };
        let mut node = &**input;
        let startup = self.outer_filter && node.comparison_slot().is_some();
        if let Node::Filter { input, predicates } = node {
            if predicates.len() != self.filters.len() { return None; }
            node = input;
        } else if !self.filters.is_empty() {
            return None;
        }
        let Node::BindOuter { input } = node else { return None };
        subplan.push("SubPlan any_1".into());
        let mut scan = super::loop_scan(access, &self.range, input)?;
        if startup {
            let mut result = vec!["Result".into(), format!("  One-Time Filter: {}", and(&self.filters))];
            super::joins::child(&mut result, scan);
            scan = result;
        } else if !self.filters.is_empty() {
            scan.insert(1,format!("  Filter: {}", and(&self.filters)));
        }
        super::joins::child(subplan, scan);
        let hash = if probe.independent { "hashed " } else { "" };
        let predicate = format!("(ANY ({} = ({hash}SubPlan any_1).col1))", self.subject);
        Some(if self.negated { format!("(NOT {predicate})") } else { predicate })
    }
}

fn inner_path(
    access: &Access<'_>, range: &Range, inner: &Inner<BindingId, catalog::Oid>, pad: &str,
) -> Option<Vec<String>> {
    let mut lines = Vec::new();
    let mut indent = pad.to_string();
    let table = match inner {
        Inner::Table(table) => table,
        Inner::Query(plan) => match &plan.root {
            Node::Aggregate { input, input_layout, keys, sets, expressions, hashed } => {
                let key_sets = plan::hash_group_keys(sets, input_layout, expressions);
                if !hashed && !key_sets { return None; }
                let mixed = sets.iter().any(|set| set.key_count == 0);
                let name = if mixed { "MixedAggregate" } else { "HashAggregate" };
                lines.push(format!("{indent}->  {name}"));
                indent.push_str("      ");
                let alias = quote(range.alias.clone());
                let group = |order: &[plan::SortKey]| {
                    let names = super::ordered::input_names(access, input, order)?;
                    Some(order.iter().map(|key| format!("{alias}.{}", names[key.slot.0]))
                        .collect::<Vec<_>>().join(", "))
                };
                if *hashed {
                    lines.push(format!("{indent}Group Key: {}", group(keys)?));
                } else {
                    for set in sets.iter().filter(|s| s.key_count > 0) {
                        lines.push(format!("{indent}Hash Key: {}", group(&set.order[..set.key_count])?));
                    }
                    lines.extend(sets.iter().filter(|s| s.key_count == 0)
                        .map(|_| format!("{indent}Group Key: ()")));
                }
                base(input)?
            }
            node @ Node::Scan { .. } => {
                lines.push(format!("{indent}->  {}", range.path(access, node, false)?));
                return Some(lines);
            }
            node => base(node)?,
        },
    };
    lines.push(format!("{indent}->  {}", range.scan(access, table, false)?));
    Some(lines)
}

/// Follow each probe slot through the build projection to the original
/// input column. The grouping order can differ from either table's layout.
pub(super) fn grouped(
    access: &Access<'_>, left: &Range, right: &Range, node: &Node, prefix: &str, pad: &str, filters: &[String],
) -> Option<Vec<String>> {
    use super::joined_membership::column;
    let Node::Join {
        outer, inner: Inner::Query(plan), condition,
        method: JoinMethod::HashPairs { keys, build_left: false, .. },
    } = node else { return None };
    if condition.output != JoinOutput::Matches || condition.left_nulls.is_some()
        || keys.len() != condition.predicates.len() { return None; }
    let source = match outer.as_ref() {
        Node::Filter { predicates, input } if predicates.len() == filters.len() => input.as_ref(),
        node if filters.is_empty() => node,
        _ => return None,
    };
    let Node::Scan { table: lhs, .. } = source else { return None };
    let Node::Aggregate { hashed: true, input, keys: groups, expressions, .. } = &plan.root
        else { return None };
    let Node::Scan { table: rhs, .. } = &**input else { return None };
    if expressions.len() != groups.len() || keys.is_empty() { return None; }
    let mut conditions = Vec::new();
    let group_keys = groups.iter().map(|k| column(right, access, rhs, k.slot.0)).collect::<Option<Vec<_>>>()?;
    for (l, r) in keys {
        let plan::AggregateExpr::GroupKey(slot) = expressions.get(r.0)? else { return None };
        let a = column(left, access, lhs, l.0)?;
        let b = column(right, access, rhs, slot.0)?;
        conditions.push(format!("({a} = {b})"));
    }
    let mut lines = vec![
        format!("{prefix}Hash Join"),
        format!("{pad}  Hash Cond: {}", and(&conditions)),
        format!("{pad}  ->  {}", left.scan(access, lhs, false)?),
    ];
    if !filters.is_empty() { lines.push(format!("{pad}        Filter: {}", and(filters))); }
    lines.extend([
        format!("{pad}  ->  Hash"),
        format!("{pad}        ->  HashAggregate"),
        format!("{pad}              Group Key: {}", group_keys.join(", ")),
        format!("{pad}              ->  {}", right.scan(access, rhs, false)?),
    ]);
    Some(lines)
}

pub(super) fn split(
    access: &Access<'_>, [left, right, lookup]: [Range; 3], node: &Node, filters: Vec<String>,
) -> Option<Vec<String>> {
    use super::joined_membership::column;
    let Node::Join {
        outer, inner: Inner::Table(table), condition,
        method: JoinMethod::HashPairs { keys, build_left, .. },
    } = node else { return None };
    if condition.output != JoinOutput::Matches || condition.left_nulls.is_some() { return None; }
    let [(group, correlated)] = keys.as_slice() else { return None };
    let Node::Join {
        inner: Inner::Query(plan), method: JoinMethod::HashPairs { widths, .. }, ..
    } = outer.as_ref() else { return None };
    let Node::Aggregate { input, expressions, .. } = &plan.root else { return None };
    let plan::AggregateExpr::GroupKey(key) = expressions.get(group.0.checked_sub(widths.0)?)? else { return None };
    let c = column(&lookup, access, base(input)?, key.0)?;
    let b = column(&right, access, table, correlated.0)?;
    let scan = right.scan(access, table, false)?;
    let mut lines = vec!["Hash Join".into()];
    if *build_left {
        lines.push(format!("  Hash Cond: ({b} = {c})"));
        lines.push(format!("  ->  {scan}"));
        lines.push("  ->  Hash".into());
        lines.extend(grouped(access, &left, &lookup, outer, "        ->  ", "            ", &filters)?);
    } else {
        lines.push(format!("  Hash Cond: ({c} = {b})"));
        lines.extend(grouped(access, &left, &lookup, outer, "  ->  ", "      ", &filters)?);
        lines.push("  ->  Hash".into());
        lines.push(format!("        ->  {scan}"));
    }
    Some(lines)
}

impl OnProbe {
    fn minimum_path(
        &self, access: &Access<'_>, side: &Range, node: &Node, output: &str, pad: &str,
        lines: &mut Vec<String>,
    ) -> Option<()> {
        use super::joined_membership::column;
        let Node::Join {
            outer, inner: Inner::Query(plan), method: JoinMethod::NestedLoop { probe: None }, condition,
        } = node else { return None };
        if !condition.lateral || condition.output != JoinOutput::Matches || !condition.predicates.is_empty() {
            return None;
        }
        let lhs = base(outer)?;
        let Node::Filter { input, predicates } = &plan.root else { return None };
        if predicates.len() != 1 { return None; }
        let Node::ScalarSubquery { input, .. } = input.as_ref() else { return None };
        let Node::Limit { input, offset: 0, count: 1 } = input.as_ref() else { return None };
        let Node::Projection { input, expressions: plan::Projection::Expressions { items, .. } } =
            input.as_ref() else { return None };
        let [plan::ProjectionItem::Forward(slot)] = items.as_slice() else { return None };
        let Node::Filter { input, predicates } = input.as_ref() else { return None };
        if predicates.len() != self.filters.len() { return None; }
        let Node::Scan { table, access: ScanAccess::Secondary {
            index, key: plan::IndexSearch::SignedRange { lower, upper },
        }} = input.as_ref() else { return None };
        if (*lower, *upper) != (i64::from(i32::MIN), i64::from(i32::MAX)) { return None; }
        let binding = access.binding(table).ok()?;
        let (_, leaf) = binding.leaves().next()?;
        let meta = leaf.logical_indexes().find(|i| i.oid == *index)?;
        let index = quote(String::from_utf8(meta.name.to_vec()).ok()?);
        let key = quote(String::from_utf8(leaf.codec().columns().get(slot.0)?.name.clone()).ok()?);
        let range = self.range.relation(access, table, false)?;
        lines.push(format!("{pad}->  Nested Loop"));
        let pad = format!("{pad}      ");
        lines.push(format!("{pad}->  {}", side.path(access, outer, false)?));
        let pad = match condition.reuse {
            InnerReuse::MemoizePair { slots: [x, y] } => {
                let a = column(side, access, lhs, x.0)?;
                let b = column(side, access, lhs, y.0)?;
                lines.push(format!("{pad}->  Memoize"));
                lines.push(format!("{pad}      Cache Key: {a}, {b}"));
                lines.push(format!("{pad}      Cache Mode: binary"));
                format!("{pad}      ")
            }
            InnerReuse::Scan => pad,
            _ => return None,
        };
        lines.push(format!("{pad}->  Subquery Scan on unnamed_subquery"));
        lines.push(format!("{pad}      Filter: ({} = unnamed_subquery.{output})", self.subject));
        lines.push(format!("{pad}      ->  Result"));
        lines.push(format!("{pad}            Replaces: MinMaxAggregate"));
        lines.push(format!("{pad}            InitPlan minmax_1"));
        lines.push(format!("{pad}              ->  Limit"));
        lines.push(format!("{pad}                    ->  Index Scan using {index} on {range}"));
        lines.push(format!("{pad}                          Index Cond: ({key} IS NOT NULL)"));
        lines.push(format!("{pad}                          Filter: {}", and(&self.filters)));
        Some(())
    }
}
