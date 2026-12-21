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

//! Show quantified expressions over constant row sources. Inspect the
//! physical probe to distinguish tuple materialization from hashed inputs.
use super::*;
use scalar::PhysicalExprKind;
use sql_types::Oid;

pub(in crate::session::explain) struct Labels {
    subject: String,
    init: Option<query::Comparison>,
    rows: Vec<String>,
    verbose: bool,
}

pub(super) fn literal(expr: &Expr) -> Option<String> {
    let value = select::constant_value(expr)?;
    let ty = expr.sql_type()?;
    if ty.record_fields().is_some() {
        let bytes = value.as_bytes().ok()??;
        let raw = std::str::from_utf8(bytes).ok()?;
        return Some(format!("'{}'::record", raw.replace('\'', "''")));
    }
    let oid = ty.builtin()?;
    if value.is_null() {
        return Some(format!("NULL::{}", oid.display_name()));
    }
    let raw = scalar::type_output(&value, oid).ok()?;
    Some(if oid == Oid::INT4 && !raw.starts_with('-') {
        raw
    } else {
        format!("'{}'::{}", raw.replace('\'', "''"), oid.display_name())
    })
}

fn singleton(q: &Query<'_>) -> Option<String> {
    let [target] = q.projection.as_slice() else {
        return None;
    };
    if !q.relations.is_empty() || !q.filter.is_empty() || q.set.is_some() {
        return None;
    }
    literal(&target.expression)
}

fn result(node: &Node) -> bool {
    matches!(node,Node::Projection{input,..} if matches!(input.as_ref(),Node::OneRow))
}

impl Labels {
    pub(super) fn capture(q: &Query<'_>, verbose: bool) -> Option<Self> {
        let [child] = q.subqueries.as_slice() else {
            return None;
        };
        let [item] = q.projection.as_slice() else {
            return None;
        };
        if !q.relations.is_empty() || !q.filter.is_empty() {
            return None;
        }
        let Expr::Predicate(p) = &item.expression else {
            return None;
        };
        let Predicate::Compare {
            left,
            operator,
            right: Expr::Quantified { any, .. },
            ..
        } = p.as_ref()
        else {
            return None;
        };
        let op = codegen::key_comparison(*operator)?;
        let subject = literal(left)?;
        if !any {
            let [inner] = child.subqueries.as_slice() else { return None };
            let [target] = child.projection.as_slice() else { return None };
            if !child.relations.is_empty() || !child.filter.is_empty() || child.set.is_some()
                || !matches!(target.expression, Expr::Subquery { kind:query::SubqueryKind::Scalar,.. }) { return None; }
            return Some(Self { subject, init: Some(op), rows: vec![singleton(inner)?], verbose });
        }
        if op != query::Comparison::Eq { return None; }
        let rows = match child.set.as_deref() {
            Some(query::SetOperation {
                operator: sql_types::query::SetOperator::UnionAll,
                input: query::SetInput::Compound(branches),
            }) => branches
                .iter()
                .map(|b| singleton(&b.query))
                .collect::<Option<_>>()?,
            None => vec![singleton(child)?],
            _ => return None,
        };
        Some(Self {
            subject,
            init: None,
            rows,
            verbose,
        })
    }

    pub(super) fn render(self, root: &Node, node: &Node) -> Option<Vec<String>> {
        let Node::ScalarApply { outer, probes } = node else {
            return None;
        };
        let [probe] = probes.as_slice() else {
            return None;
        };
        if !matches!(outer.as_ref(), Node::OneRow) {
            return None;
        }
        if let Some(op) = self.init {
            return self.render_init(probe, op);
        }
        let (hashed, materialize) = match &probe.kind {
            plan::ProbeKind::Array(_) if probe.independent => {
                let Node::Projection {
                    expressions: plan::Projection::Expressions { items, .. },
                    ..
                } = root
                else {
                    return None;
                };
                let [plan::ProjectionItem::Compute { expr, .. }] = items.as_slice() else {
                    return None;
                };
                let PhysicalExprKind::Truth(subject) = expr.kind() else {
                    return None;
                };
                let PhysicalExprKind::ArrayAccess {
                    array,
                    membership: true,
                    ..
                } = subject.kind()
                else {
                    return None;
                };
                array.input_slot()?;
                (true, false)
            }
            plan::ProbeKind::RowTest {
                materialize: true,
                any: true,
                ..
            } => (false, true),
            _ => return None,
        };
        let name = "SubPlan any_1";
        let mut lines = vec!["Result".to_string()];
        if self.verbose {
            let strategy = if hashed { "hashed " } else { "" };
            lines.push(format!(
                "  Output: (ANY ({} = ({strategy}{name}).col1))",
                self.subject
            ));
        }
        lines.push(format!("  {name}"));
        let indent = match &probe.input {
            Node::Append { children }
                if children.len() == self.rows.len() && children.iter().all(result) =>
            {
                lines.push("    ->  Append".into());
                "          "
            }
            node if result(node) && self.rows.len() == 1 => {
                if materialize {
                    lines.push("    ->  Materialize".into());
                    if self.verbose {
                        lines.push(format!("          Output: {}", self.rows[0]));
                    }
                    "          "
                } else {
                    "    "
                }
            }
            _ => return None,
        };
        for value in self.rows {
            lines.push(format!("{indent}->  Result"));
            if self.verbose {
                lines.push(format!("{indent}      Output: {value}"));
            }
        }
        Some(lines)
    }
}

/// Non-literal VALUES rows retain local plans. Bind their labels in row
/// order, without confusing the cell's range table with the outer SELECT.
pub(in crate::session::explain) struct ValueRows {
    width: usize,
    verbose: bool,
    constants: Vec<Option<String>>,
}

impl ValueRows {
    pub(super) fn capture(q: &Query<'_>, verbose: bool) -> Option<Self> {
        let [RangeTableEntry::Derived { query, .. }] = q.relations.as_slice() else {
            return None;
        };
        if !query.options.values_list
            || !q.filter.is_empty()
            || !q.order.is_empty()
            || q.limit.is_some()
            || q.projection.len() != query.projection.len()
            || !q.projection.iter().enumerate().all(|(i, item)| {
                matches!(&item.expression, Expr::Column(query::ColumnRef::Column(v))
                    if v.identity == query::ColumnIdentity::Output(query::OutputOrdinal(i)))
            })
        {
            return None;
        }
        let query::SetInput::Compound(rows) = &query.set.as_ref()?.input else {
            return None;
        };
        let constants = rows
            .iter()
            .map(|r| {
                let [child] = r.query.subqueries.as_slice() else {
                    return None;
                };
                let [item] = child.projection.as_slice() else {
                    return None;
                };
                literal(&item.expression)
            })
            .collect();
        Some(Self {
            width: q.projection.len(),
            verbose,
            constants,
        })
    }

    pub(super) fn render(self, node: &Node) -> Option<Vec<String>> {
        let Node::ValueRows { children } = node else {
            return None;
        };
        if children.len() != self.constants.len() {
            return None;
        }
        let mut lines = Vec::new();
        let mut names = std::collections::BTreeSet::new();
        let mut scan = |lines: &mut Vec<String>, indent: &str, width| {
            let name = quote(sql_types::postgres::identifier::unique(
                "*VALUES*", &mut names,
            ));
            lines.push(format!("{indent}Values Scan on {name}"));
            if self.verbose {
                let terms = (1..=width)
                    .map(|i| format!("{name}.column{i}"))
                    .collect::<Vec<_>>();
                lines.push(format!(
                    "{}Output: {}",
                    " ".repeat(indent.len() + 2),
                    terms.join(", ")
                ));
            }
        };
        scan(&mut lines, "", self.width);
        let mut number = 0;
        for (program, value) in children.iter().zip(self.constants) {
            let mut row = program;
            while let Node::Projection { input, .. } = row {
                row = input;
            }
            match row {
                Node::OneRow => (),
                Node::ScalarApply { outer, probes } if matches!(&**outer, Node::OneRow) => {
                    let Node::Projection {
                        expressions: plan::Projection::Expressions { items, .. },
                        ..
                    } = program
                    else {
                        return None;
                    };
                    // ARRAY(SELECT ...) also uses ProbeKind::Array. Only
                    // the membership consumer is a quantified subplan.
                    let mut inputs = probes.iter();
                    for item in items {
                        let plan::ProjectionItem::Compute { expr, .. } = item else {
                            continue;
                        };
                        let (PhysicalExprKind::Not(subject) | PhysicalExprKind::Truth(subject)) =
                            expr.kind()
                        else {
                            return None;
                        };
                        let PhysicalExprKind::ArrayAccess {
                            array,
                            membership: true,
                            ..
                        } = subject.kind()
                        else {
                            return None;
                        };
                        array.input_slot()?;
                        let probe = inputs.next()?;
                        if !probe.independent || !matches!(probe.kind, plan::ProbeKind::Array(_)) {
                            return None;
                        }
                        let mut input = &probe.input;
                        while let Node::Projection { input: next, .. }
                        | Node::BindOuter { input: next } = input
                        {
                            input = next;
                        }
                        let Node::Values { rows } = input else {
                            return None;
                        };
                        number += 1;
                        lines.push(format!("  SubPlan any_{number}"));
                        scan(&mut lines, "    ->  ", rows.first()?.len());
                    }
                    if inputs.next().is_some() {
                        return None;
                    }
                }
                Node::ScalarSubquery { input, .. } if result(input) => {
                    number += 1;
                    lines.push(format!("  InitPlan expr_{number}"));
                    lines.push("    ->  Result".to_owned());
                    if self.verbose {
                        lines.push(format!("          Output: {}", value?));
                    }
                }
                _ => return None,
            }
        }
        Some(lines)
    }
}

/// A non-indexable quantified comparison keeps the operator selected by
/// binding and compares each tuple, including NULLs, with every subject.
pub(in crate::session::explain) struct RowFilter {
    outer: Range,
    inner: Range,
    symbol: String,
    subject: String,
    negated: bool,
}

impl RowFilter {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        if verbose || q.limit.is_some() || !q.order.is_empty() {
            return None;
        }
        let [source] = q.relations.as_slice() else {
            return None;
        };
        let [child] = q.subqueries.as_slice() else {
            return None;
        };
        let [table] = child.relations.as_slice() else {
            return None;
        };
        let [predicate] = q.filter.as_slice() else {
            return None;
        };
        let (test, negated) = match predicate {
            Predicate::Not(Expr::Predicate(test)) => (test.as_ref(), true),
            Predicate::Truth(Expr::Predicate(test)) => (test.as_ref(), false),
            _ => return None,
        };
        let Predicate::Compare {
            left,
            operator: query::ComparisonOperator::NamedComparison { operator, .. },
            right: Expr::Quantified { .. },
            ..
        } = test
        else {
            return None;
        };
        let outer = Range::new(source)?;
        let mut inner = Range::new(table)?;
        if outer.alias == inner.alias {
            inner.alias.push_str("_1");
        }
        Some(Self {
            outer,
            inner,
            negated,
            subject: resolver.plan_term(None, q, left, false).ok()?,
            symbol: resolver.operator_symbol(*operator).ok()?,
        })
    }

    pub(super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Filter { input, predicates } = node else {
            return None;
        };
        let [predicate] = predicates.as_slice() else {
            return None;
        };
        let term = match predicate.kind() {
            PhysicalExprKind::Not(inner) if self.negated => inner,
            PhysicalExprKind::Truth(inner) if !self.negated => inner,
            _ => return None,
        };
        term.input_slot()?;
        let Node::ScalarApply { outer, probes } = &**input else {
            return None;
        };
        let [probe] = probes.as_slice() else {
            return None;
        };
        let plan::ProbeKind::RowTest {
            materialize: true,
            any,
            ..
        } = probe.kind
        else {
            return None;
        };
        let Node::Projection { input, .. } = &probe.input else {
            return None;
        };
        let kind = if any { "ANY" } else { "ALL" };
        let condition = format!(
            "({kind} ({} {} (SubPlan any_1).col1))",
            self.subject, self.symbol
        );
        let test = if self.negated {
            format!("(NOT {condition})")
        } else {
            condition
        };
        Some(vec![
            self.outer.path(access, outer, false)?,
            format!("  Filter: {test}"),
            "  SubPlan any_1".into(),
            "    ->  Materialize".into(),
            format!("          ->  {}", self.inner.path(access, input, false)?),
        ])
    }
}

impl Labels {
    fn render_init(self, probe: &plan::ScalarProbe<BindingId, catalog::Oid>, op: query::Comparison) -> Option<Vec<String>> {
        if !probe.independent || !matches!(probe.kind, plan::ProbeKind::Array(_)) {
            return None;
        }
        let Node::Projection { input, .. } = &probe.input else { return None };
        let Node::ScalarApply { outer, probes } = input.as_ref() else { return None };
        let [scalar] = probes.as_slice() else { return None };
        let Node::Projection { input, .. } = &scalar.input else { return None };
        let one = |node: &Node| matches!(node, Node::OneRow)
            || matches!(node, Node::BindOuter { input } if matches!(**input, Node::OneRow));
        if !scalar.independent || !matches!(scalar.kind, plan::ProbeKind::Scalar)
            || !one(input) || !one(outer) {
            return None;
        }
        let [value] = self.rows.as_slice() else { return None };
        let mut lines = vec!["Result".into()];
        if self.verbose {
            lines.push(format!("  Output: (ALL ({} {} (SubPlan all_1).col1))", self.subject, op.symbol()));
        }
        lines.extend(["  SubPlan all_1".into(), "    ->  Materialize".into()]);
        if self.verbose {
            lines.push("          Output: ((InitPlan expr_1).col1)".into());
        }
        lines.extend(["          InitPlan expr_1".into(), "            ->  Result".into()]);
        if self.verbose {
            lines.push(format!("                  Output: {value}"));
        }
        lines.push("          ->  Result".into());
        if self.verbose {
            lines.push("                Output: (InitPlan expr_1).col1".into());
        }
        Some(lines)
    }
}

pub(super) fn aggregate_input(q: &Query<'_>) -> Option<Range> {
    let [source] = q.relations.as_slice() else { return None };
    let [child] = q.subqueries.as_slice() else { return None };
    let [target] = q.projection.as_slice() else { return None };
    let Expr::Predicate(test) = &target.expression else { return None };
    let Predicate::Compare { left, right: Expr::Quantified { any: true, .. }, .. } = &**test
        else { return None };
    if !left.contains_aggregate() || !q.filter.is_empty() || !q.having.is_empty() { return None; }
    singleton(child)?;
    Range::new(source)
}

pub(super) fn render_aggregate(range: Range, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
    let Node::ScalarApply { outer, probes } = node else { return None };
    let [probe] = probes.as_slice() else { return None };
    if !probe.independent || !matches!(probe.kind, plan::ProbeKind::Array(_)) || !result(&probe.input) {
        return None;
    }
    let Node::Aggregate { input, keys, hashed: false, .. } = &**outer else { return None };
    if !keys.is_empty() { return None; }
    Some(vec!["Aggregate".into(), format!("  ->  {}", range.scan(access, base(input)?, false)?),
        "  SubPlan any_1".into(), "    ->  Result".into()])
}

/// A scalar subquery over an ungrouped aggregate supplies a single
/// expression to its caller, including when the input scan is empty.
pub(super) struct ScalarAggregate {
    outer: String,
    inner: String,
    scan: Option<(Range, String)>,
    verbose: bool,
}

impl ScalarAggregate {
    pub(super) fn capture(resolver: catalog::Resolver<'_, '_>, mut q: &Query<'_>, verbose: bool) -> Option<Self> {
        fn aggregate<'a>(q: &'a Query<'_>) -> Option<(&'a query::ProcedureRef, &'a Expr)> {
            let [target] = q.projection.as_slice() else { return None };
            let Expr::Aggregate(call) = &target.expression else { return None };
            let [arg] = call.arguments.as_slice() else { return None };
            if call.filter.is_some() || call.distinct || !call.order.is_empty() { return None; }
            Some((call.function.as_ref()?, arg))
        }
        while let [entry] = q.relations.as_slice() {
            let [target] = q.projection.as_slice() else { return None };
            if !matches!(target.expression, Expr::Column(_)) { return None; }
            q = match entry {
                RangeTableEntry::CommonTable { reference, .. } if reference.levels == 0 =>
                    &q.common_tables.get(reference.index)?.query,
                RangeTableEntry::Derived { query, .. } => query,
                _ => return None,
            };
        }
        if !q.relations.is_empty() { return None; }
        let (outer, Expr::Subquery { index, kind: query::SubqueryKind::Scalar, .. }) = aggregate(q)? else { return None };
        let sub = q.subqueries.get(*index)?;
        let (inner, arg @ Expr::Column(_)) = aggregate(sub)? else { return None };
        let [entry] = sub.relations.as_slice() else { return None };
        let scan = if let Some(range) = Range::new(entry) {
            Some((range, resolver.plan_term(None, sub, arg, true).ok()?))
        } else { None };
        Some(Self {
            outer: resolver.function_label(outer.oid).ok()?,
            inner: resolver.function_label(inner.oid).ok()?,
            scan, verbose,
        })
    }

    pub(super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        fn bare(mut node: &Node) -> &Node {
            while let Node::Projection { input, expressions: plan::Projection::Prefix(1) } = node {
                node = input;
            }
            node
        }
        fn input(node: &Node) -> Option<&Node> {
            let Node::Aggregate { keys, input, expressions, hashed: false, .. } = bare(node) else { return None };
            if !keys.is_empty() { return None; }
            let slot = match expressions.as_slice() {
                [plan::AggregateExpr::Extremum { slot, .. }] => *slot,
                [plan::AggregateExpr::Call(call)] => call.unary_input()?,
                _ => return None,
            };
            (slot.0 == 0).then(|| bare(input))
        }
        let Node::ScalarSubquery { input: init, .. } = input(node)? else { return None };
        let leaf = input(init)?;
        let (scan, column) = match (leaf, self.scan) {
            (Node::Values { rows }, None) if rows.iter().all(|row| row.len() == 1) => (
                r#"Values Scan on "*VALUES*""#.to_owned(), r#""*VALUES*".column1"#.to_owned()),
            (leaf, Some((range, column))) => (range.scan(access, base(leaf)?, self.verbose)?, column),
            _ => return None,
        };
        let mut lines = vec!["Aggregate".to_owned()];
        if self.verbose { lines.push(format!("  Output: {}((InitPlan expr_1).col1)", self.outer)); }
        lines.extend(["  InitPlan expr_1".into(), "    ->  Aggregate".into()]);
        if self.verbose { lines.push(format!("          Output: {}({column})", self.inner)); }
        lines.push(format!("          ->  {scan}"));
        if self.verbose { lines.push(format!("                Output: {column}")); }
        // ScalarSubquery emits one result tuple, supplying NULL if its input is empty.
        lines.push("  ->  Result".into());
        Some(lines)
    }
}
