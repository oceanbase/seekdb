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

//! Bind SQL labels to window output slots before lowering. The physical
//! tree supplies the operator order, sort directions and stopping predicates.
use super::{integer, quote, Access, Expr, Node, Query, Range, RangeTableEntry};
use sql_types::postgres::builtins::procedure as proc;
use sql_types::query::{FrameBound, FrameExclusion, FrameUnit};

struct Window {
    call: String,
    reference: Option<String>,
    partition: Vec<String>,
    order: Vec<String>,
    frame: String,
    ranking: bool,
}

enum Source {
    Table(Range),
    Generator(String),
    Grouped {
        base: Range,
        keys: Vec<String>,
    },
    Scalar,
    Pair {
        left: Range,
        right: Range,
        terms: [String; 2],
        inner_key: String,
    },
}

pub(super) struct Labels {
    source: Source,
    windows: Vec<Option<Window>>,
    targets: Vec<String>,
    inputs: Vec<String>,
    verbose: bool,
    project: bool,
    derived: Option<(String, Vec<String>)>,
    filters: Vec<String>,
}

fn frame(w: &query::Window) -> Option<String> {
    if !w.frame_written {
        return Some(String::new());
    }
    let unit = match w.frame.unit {
        FrameUnit::Rows => "ROWS",
        FrameUnit::Range => "RANGE",
        FrameUnit::Groups => "GROUPS",
    };
    let bound = |kind, index: usize| {
        Some(match kind {
            FrameBound::CurrentRow => "CURRENT ROW".into(),
            FrameBound::UnboundedPreceding => "UNBOUNDED PRECEDING".into(),
            FrameBound::UnboundedFollowing => "UNBOUNDED FOLLOWING".into(),
            FrameBound::Preceding | FrameBound::Following => {
                let value = &w.frame_offsets[index].as_ref()?.value;
                let text = integer(value)?;
                let text = if value.sql_type()?.oid() == sql_types::Oid::INT8 {
                    format!("'{text}'::bigint")
                } else {
                    text
                };
                let side = if kind == FrameBound::Preceding {
                    "PRECEDING"
                } else {
                    "FOLLOWING"
                };
                format!("{text} {side}")
            }
        })
    };
    let exclusion = match w.frame.exclusion {
        FrameExclusion::NoOthers => "",
        FrameExclusion::CurrentRow => " EXCLUDE CURRENT ROW",
        FrameExclusion::Ties => " EXCLUDE TIES",
        FrameExclusion::Group => " EXCLUDE GROUP",
    };
    Some(format!(
        "{unit} BETWEEN {} AND {}{exclusion}",
        bound(w.frame.start, 0)?,
        bound(w.frame.end, 1)?
    ))
}

fn filters(
    resolver: catalog::Resolver<'_, '_>,
    q: &Query<'_>,
    qualified: bool,
) -> Option<Vec<String>> {
    q.filter
        .iter()
        .map(|p| {
            resolver
                .plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), qualified)
                .ok()
        })
        .collect()
}

impl Labels {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        outer: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        let (q, derived) = match outer.relations.as_slice() {
            [entry @ RangeTableEntry::Derived { query, .. }]
                if !outer
                    .projection
                    .iter()
                    .any(|t| t.expression.contains_window()) =>
            {
                let name = quote(std::str::from_utf8(entry.visible_name()).ok()?.to_owned());
                (&**query, Some((name, filters(resolver, outer, true)?)))
            }
            _ => (outer, None),
        };
        if !q
            .projection
            .iter()
            .any(|item| matches!(item.expression, Expr::Window(_)))
        {
            return None;
        }
        let source = match q.relations.as_slice() {
            [RangeTableEntry::Derived { query: child, .. }]
                if q.grouping.is_some()
                    && !verbose
                    && child.filter.is_empty()
                    && !child.options.distinct
                    && child.limit.is_none() =>
            {
                let [table] = child.relations.as_slice() else {
                    return None;
                };
                let mut keys = Vec::new();
                for key in &q.grouping.as_ref()?.keys {
                    let expr = match &key.expression {
                        Expr::OutputRef { index, .. } => &q.projection.get(index.0)?.expression,
                        e => e,
                    };
                    let Expr::Column(query::ColumnRef::Column(var)) = expr else {
                        return None;
                    };
                    let query::ColumnIdentity::Output(index) = var.identity else {
                        return None;
                    };
                    let expr = &child.projection.get(index.0)?.expression;
                    keys.push(resolver.plan_term(None, child, expr, true).ok()?);
                }
                Source::Grouped {
                    base: Range::new(table)?,
                    keys,
                }
            }
            [RangeTableEntry::Derived { query, .. }]
                if query.relations.is_empty()
                    && matches!(query.projection.as_slice(),[t] if matches!(t.expression, Expr::Subquery {..})) =>
            {
                Source::Scalar
            }
            [RangeTableEntry::Generator { argument: Expr::Call {
                function: super::Function::Procedure(p), .. }, alias, .. }] => {
                let name = resolver.function_label(p.oid).ok()?;
                let alias = quote(String::from_utf8(alias.to_vec()).ok()?);
                Source::Generator(if alias == name { name } else { format!("{name} {alias}") })
            }
            [source] => Source::Table(Range::new(source)?),
            [left, right] => {
                let predicates = match q.sources.single_root()? {
                    query::Source::Join { kind: query::JoinKind::Inner, conditions, .. }
                        if !conditions.is_empty() => conditions.as_slice(),
                    _ => q.filter.as_slice(),
                };
                let [query::Predicate::Compare {
                    left: a, right: b, ..
                }] = predicates
                else {
                    return None;
                };
                let Expr::Column(query::ColumnRef::Column(var)) = a else {
                    return None;
                };
                let terms = if var.relation.0 == 0 { [a, b] } else { [b, a] };
                let label = |e| resolver.plan_term(None, q, e, true).ok();
                Source::Pair {
                    left: Range::new(left)?,
                    right: Range::new(right)?,
                    terms: [label(terms[0])?, label(terms[1])?],
                    inner_key: resolver.plan_term(None, q, terms[1], false).ok()?,
                }
            }
            _ => return None,
        };
        let qualified = derived.is_some() || verbose || matches!(source, Source::Pair { .. });
        let term = |e: &Expr| {
            if matches!(source, Source::Scalar)
                && matches!(e,Expr::Column(query::ColumnRef::Column(v)) if v.identity==query::ColumnIdentity::Output(query::OutputOrdinal(0)))
            {
                Some("(InitPlan expr_1).col1".into())
            } else {
                resolver.plan_term(None, q, e, qualified).ok()
            }
        };
        let mut inputs = Vec::new();
        let mut targets = Vec::new();
        let mut windows = Vec::new();
        for item in &q.projection {
            let Expr::Window(w) = &item.expression else {
                targets.push(resolver.plan_term(None, q, &item.expression, false).ok()?);
                windows.push(None);
                continue;
            };
            let sort_term = |e: &Expr| {
                let value = term(e)?;
                Some(if matches!(e, Expr::Call { .. }) {
                    format!("({value})")
                } else {
                    value
                })
            };
            let partition = w
                .specification
                .partition
                .iter()
                .map(sort_term)
                .collect::<Option<Vec<_>>>()?;
            let order = w
                .specification
                .order
                .iter()
                .map(|k| sort_term(&k.expression))
                .collect::<Option<Vec<_>>>()?;
            for key in w
                .specification
                .partition
                .iter()
                .chain(w.specification.order.iter().map(|k| &k.expression))
            {
                let value = resolver.plan_term(None, q, key, false).ok()?;
                if !inputs.contains(&value) {
                    inputs.push(value);
                }
            }
            let args = if w.function.oid == proc::COUNT_STAR && w.arguments.is_empty() {
                "*".into()
            } else {
                w.arguments
                    .iter()
                    .map(term)
                    .collect::<Option<Vec<_>>>()?
                    .join(", ")
            };
            let name = resolver
                .function_label(w.alias.unwrap_or(w.function.oid))
                .ok()?;
            let nulls = if w.ignore_nulls { " IGNORE NULLS" } else { "" };
            let call = format!("{name}({args}){nulls}");
            let reference = w
                .reference
                .as_ref()
                .map(|n| String::from_utf8(n.clone()).map(quote))
                .transpose()
                .ok()?;
            let ranking = matches!(
                w.function.oid,
                proc::ROW_NUMBER
                    | proc::RANK
                    | proc::DENSE_RANK
                    | proc::NTILE
                    | proc::PERCENT_RANK
                    | proc::CUME_DIST
            );
            windows.push(Some(Window {
                call,
                reference,
                partition,
                order,
                frame: frame(w)?,
                ranking,
            }));
            targets.push(String::new());
        }
        for target in targets.iter().filter(|s| !s.is_empty()) {
            if !inputs.contains(target) {
                inputs.push(target.clone());
            }
        }
        let hidden_keys = inputs.iter().any(|key| !targets.contains(key));
        Some(Self {
            source,
            windows,
            targets,
            inputs,
            verbose,
            project: derived.is_some() && (hidden_keys || outer.projection.len() != q.projection.len() ||
                outer.projection.iter().enumerate().any(|(i,t)| !matches!(&t.expression,
                    Expr::Column(query::ColumnRef::Column(v)) if v.identity == query::ColumnIdentity::Output(query::OutputOrdinal(i))))),
            derived,
            filters: filters(resolver, q, false)?,
        })
    }

    pub(super) fn render(self, access: &Access<'_>, mut node: &Node) -> Option<Vec<String>> {
        let mut lines = Vec::new();
        let mut depth = 0;
        let mut layers = Vec::new();
        let mut initplans = 0;
        let mut projected = false;
        let mut final_nodes = Vec::new();

        loop {
            match node {
                Node::Limit { input, .. } if layers.is_empty() => {
                    push(&mut lines, depth, "Limit".into());
                    depth += 1;
                    node = input;
                }
                Node::Projection { input, .. } => {
                    projected |= layers.is_empty();
                    node = input;
                }
                Node::ScalarApply { outer, probes } if !layers.is_empty() => {
                    for probe in probes {
                        if !probe.independent
                            || !matches!(probe.kind, executor::plan::ProbeKind::Scalar)
                        {
                            return None;
                        }
                        let Node::Projection { input, .. } = &probe.input else {
                            return None;
                        };
                        if !matches!(&**input,Node::BindOuter {input} if matches!(&**input,Node::OneRow))
                        {
                            return None;
                        }
                        initplans += 1;
                    }
                    node = outer;
                }
                Node::Filter { input, predicates }
                    if layers.is_empty() && self.derived.is_some() =>
                {
                    let (name, terms) = self.derived.as_ref()?;
                    if predicates.len() != terms.len() {
                        return None;
                    }
                    push(&mut lines, depth, format!("Subquery Scan on {name}"));
                    attr(&mut lines, depth, "Filter", &condition(terms));

                    depth += 1;
                    node = input;
                }
                Node::Filter { input, predicates } if predicates.len() == self.filters.len() => {
                    node = input
                }
                Node::Distinct { input, .. } if layers.is_empty() => {
                    final_nodes.push(None);
                    node = input;
                }
                Node::Sort {
                    input,
                    keys,
                    presorted,
                    window_order: true,
                    ..
                } => {
                    if let Some((_, _, sort)) = layers.last_mut() {
                        *sort = Some((keys.as_slice(), *presorted));
                    } else {
                        final_nodes.push(Some((keys.as_slice(), *presorted)));
                    }
                    node = input;
                }
                Node::WindowRows {
                    input,
                    conditions,
                    outputs,
                    frame,
                    ..
                } => {
                    let mut slots: Vec<_> = outputs.iter().map(|(out, _)| out.0).collect();
                    if let Some(f) = frame {
                        slots.extend(f.outputs.iter().map(|out| out.0));
                    }
                    layers.push((slots, conditions, None));
                    node = input;
                }
                Node::WindowAggregates {
                    input,
                    conditions,
                    outputs,
                    ..
                } => {
                    layers.push((outputs.iter().map(|out| out.0).collect(), conditions, None));
                    node = input;
                }
                _ => break,
            }
        }
        if layers.is_empty() {
            return None;
        }
        if depth == 0 && self.project && projected {
            let (name, _) = self.derived.as_ref()?;
            push(&mut lines, depth, format!("Subquery Scan on {name}"));
            depth += 1;
        }
        if matches!(self.source, Source::Scalar) {
            let Node::ScalarSubquery { input, .. } = node else {
                return None;
            };
            if initplans != 0
                || !matches!(&**input,Node::Projection {input,..} if matches!(&**input,Node::OneRow))
            {
                return None;
            }
            initplans += 1;
        }
        let mut targets = self.targets.clone();
        let mut lower = self.inputs.clone();
        let mut outputs = Vec::new();
        let mut labels = Vec::new();
        let mut ordered = Vec::new();
        for (index, (slots, conditions, sort)) in layers.iter().rev().enumerate() {
            let get = |slot: usize| self.windows.get(slot)?.as_ref();
            let w = get(*slots.first()?)?;
            let name = w
                .reference
                .clone()
                .unwrap_or_else(|| format!("w{}", index + 1));
            let mut parts = Vec::new();
            if !w.partition.is_empty() {
                parts.push(format!("PARTITION BY {}", w.partition.join(", ")));
            }
            if !w.order.is_empty() {
                parts.push(format!("ORDER BY {}", w.order.join(", ")));
            }
            if slots
                .iter()
                .all(|slot| get(*slot).is_some_and(|x| x.ranking))
            {
                parts.push("ROWS UNBOUNDED PRECEDING".into());
            } else if !w.frame.is_empty() {
                parts.push(w.frame.clone());
            }
            let mut runs = Vec::new();
            for c in &conditions.stop {
                let lhs = format!("{} OVER {name}", get(c.slot.0)?.call);
                let op = c.operator.symbol();
                runs.push(if c.bound_first {
                    format!("({} {op} {lhs})", c.bound)
                } else {
                    format!("({lhs} {op} {})", c.bound)
                });
            }
            let mut keys = Vec::new();
            if let Some((sort, _)) = sort {
                if sort.len() < w.partition.len() || sort.len() > w.partition.len() + w.order.len()
                {
                    return None;
                }
                for (key, label) in sort.iter().zip(w.partition.iter().chain(&w.order)) {
                    keys.push(sort_key(key, label.clone()));
                }
            }
            ordered.push(lower.clone());
            for &slot in slots {
                let call = format!("{} OVER {name}", get(slot)?.call);
                lower.push(call.clone());
                targets[slot] = if index + 1 == layers.len() {
                    call
                } else {
                    format!("({call})")
                };
            }
            let mut out = lower.clone();
            if index + 1 == layers.len() {
                out = targets.clone();
                for key in &self.inputs {
                    if !targets.contains(key) {
                        out.push(key.clone());
                    }
                }
            }
            outputs.push(out);
            labels.push((
                format!("{name} AS ({})", parts.join(" ")),
                runs,
                keys,
                sort.map_or(0, |(_, n)| n),
            ));
        }
        let mut recheck = Vec::new();
        for c in &layers.first()?.1.recheck {
            let lhs = targets.get(c.slot.0)?;
            let op = c.operator.symbol();
            recheck.push(if c.bound_first {
                format!("({} {op} {lhs})", c.bound)
            } else {
                format!("({lhs} {op} {})", c.bound)
            });
        }
        for final_node in final_nodes {
            if let Some((sort, prefix)) = final_node {
                let mut keys = Vec::new();
                for key in sort {
                    let slot = key.slot.0;
                    let mut label = targets.get(slot)?.clone();
                    if self.windows.get(slot)?.is_some() && !label.starts_with('(') {
                        label = format!("({label})");
                    }
                    keys.push(sort_key(key, label));
                }
                render_sort(
                    &mut lines,
                    depth,
                    &keys,
                    prefix,
                    self.verbose.then_some(&targets),
                );
            } else {
                push(&mut lines, depth, "Unique".into());
                if self.verbose {
                    attr(&mut lines, depth, "Output", &targets.join(", "));
                }
            }
            depth += 1;
        }
        for (i, (clause, runs, keys, prefix)) in labels.into_iter().enumerate().rev() {
            push(&mut lines, depth, "WindowAgg".into());
            if self.verbose {
                attr(&mut lines, depth, "Output", &outputs[i].join(", "));
            }
            attr(&mut lines, depth, "Window", &clause);
            if !runs.is_empty() {
                attr(&mut lines, depth, "Run Condition", &condition(&runs));
            }
            if i + 1 == layers.len() && !recheck.is_empty() {
                attr(&mut lines, depth, "Filter", &condition(&recheck));
            }
            if i == 0 {
                for n in 1..=initplans {
                    let pad = " ".repeat(depth * 6 + 2);
                    lines.push(format!("{pad}InitPlan expr_{n}"));
                    lines.push(format!("{pad}  ->  Result"));
                }
            }
            depth += 1;
            if !keys.is_empty() {
                render_sort(
                    &mut lines,
                    depth,
                    &keys,
                    prefix,
                    self.verbose.then_some(&ordered[i]),
                );
                depth += 1;
            }
        }
        match &self.source {
            Source::Generator(label) => {
                if !matches!(node, Node::FunctionScan { input: None, .. }) { return None; }
                push(&mut lines, depth, format!("Function Scan on {label}"));
            }
            Source::Scalar => push(&mut lines, depth, "Result".into()),
            Source::Grouped { base, keys } => {
                let Node::Aggregate {
                    hashed: true,
                    keys: group,
                    input,
                    ..
                } = node
                else {
                    return None;
                };
                if group.len() != keys.len() {
                    return None;
                }
                push(&mut lines, depth, "HashAggregate".into());
                attr(&mut lines, depth, "Group Key", &keys.join(", "));
                let mut scan = &**input;
                while let Node::Projection { input, .. } = scan {
                    scan = input;
                }
                push(&mut lines, depth + 1, base.path(access, scan, false)?);
                return Some(lines);
            }
            Source::Table(range) => {
                push(&mut lines, depth, range.path(access, node, self.verbose)?)
            }
            Source::Pair { left, right, terms, inner_key } => {
                use executor::plan::{IndexSearch, Inner, JoinMethod, JoinOutput, ScanAccess};
                if let Node::Join { outer, inner: Inner::Query(rhs), method, condition: join } = node {
                    if self.verbose || join.predicates.len() != 1 || join.output != JoinOutput::Matches
                        || join.left_nulls.is_some() || !join.on_probes.is_empty() {
                        return None;
                    }
                    let lhs = left.path(access, outer, false)?;
                    let equality = format!("({} = {})", terms[0], terms[1]);
                    match method {
                        JoinMethod::NestedLoop { probe: None } if join.lateral && matches!(
                            &rhs.root, Node::Scan { access: ScanAccess::Secondary {
                                key: IndexSearch::Outer { covered: true, .. }, .. }, .. }) => {
                            push(&mut lines, depth, "Nested Loop".into());
                            push(&mut lines, depth + 1, lhs);
                            push(&mut lines, depth + 1, right.path(access, &rhs.root, false)?);
                            attr(&mut lines, depth + 1, "Index Cond", &format!("({inner_key} = {})", terms[0]));
                        }
                        JoinMethod::Hash { outer: keys, .. } if keys.len() == 1 => {
                            let (scan, filters) = match &rhs.root {
                                Node::Filter { input, predicates } if predicates.len() == self.filters.len() =>
                                    (&**input, self.filters.as_slice()),
                                scan => (scan, &[][..]),
                            };
                            push(&mut lines, depth, "Hash Join".into());
                            attr(&mut lines, depth, "Hash Cond", &equality);
                            push(&mut lines, depth + 1, lhs);
                            push(&mut lines, depth + 1, "Hash".into());
                            push(&mut lines, depth + 2, right.path(access, scan, false)?);
                            if !filters.is_empty() {
                                attr(&mut lines, depth + 2, "Filter", &condition(filters));
                            }
                        }
                        JoinMethod::Merge { keys } if keys.len() == 1 && matches!(&rhs.root,
                            Node::Scan { access: ScanAccess::Secondary { key: IndexSearch::Tuple(_), .. }, .. }) => {
                            push(&mut lines, depth, "Merge Join".into());
                            attr(&mut lines, depth, "Merge Cond", &equality);
                            push(&mut lines, depth + 1, lhs);
                            render_sort(&mut lines, depth + 1, &terms[1..], 0, None);
                            push(&mut lines, depth + 2, right.path(access, &rhs.root, false)?);
                        }
                        _ => return None,
                    }
                    return Some(lines);
                }
                let Node::Join {
                    outer,
                    inner: Inner::Table(rhs),
                    method: JoinMethod::Merge { keys },
                    condition,
                } = node
                else {
                    return None;
                };
                if keys.len() != 1
                    || condition.predicates.len() != 1
                    || condition.output != JoinOutput::Matches
                    || condition.left_nulls.is_some()
                    || self.verbose
                {
                    return None;
                }
                push(&mut lines, depth, "Merge Join".into());
                attr(
                    &mut lines,
                    depth,
                    "Merge Cond",
                    &format!("({} = {})", terms[0], terms[1]),
                );
                for (label, scan) in terms.iter().zip([
                    left.path(access, outer, false)?,
                    right.scan(access, rhs, false)?,
                ]) {
                    render_sort(&mut lines, depth + 1, std::slice::from_ref(label), 0, None);
                    push(&mut lines, depth + 2, scan);
                }
                return Some(lines);
            }
        }
        if self.verbose {
            attr(&mut lines, depth, "Output", &self.inputs.join(", "));
        }
        if !self.filters.is_empty() {
            attr(&mut lines, depth, "Filter", &condition(&self.filters));
        }
        Some(lines)
    }
}

fn sort_key(key: &executor::plan::SortKey, mut label: String) -> String {
    if key.descending {
        label.push_str(" DESC");
    }
    if key.nulls_first != key.descending {
        label.push_str(if key.nulls_first {
            " NULLS FIRST"
        } else {
            " NULLS LAST"
        });
    }
    label
}

fn render_sort(
    lines: &mut Vec<String>,
    depth: usize,
    keys: &[String],
    prefix: usize,
    output: Option<&Vec<String>>,
) {
    push(
        lines,
        depth,
        if prefix == 0 {
            "Sort"
        } else {
            "Incremental Sort"
        }
        .into(),
    );
    if let Some(output) = output {
        attr(lines, depth, "Output", &output.join(", "));
    }
    attr(lines, depth, "Sort Key", &keys.join(", "));
    if prefix > 0 {
        attr(lines, depth, "Presorted Key", &keys[..prefix].join(", "));
    }
}

fn push(lines: &mut Vec<String>, depth: usize, term: String) {
    if depth == 0 {
        lines.push(term)
    } else {
        lines.push(format!("{}->  {term}", " ".repeat(6 * depth - 4)))
    }
}
fn attr(lines: &mut Vec<String>, depth: usize, name: &str, value: &str) {
    lines.push(format!("{}{name}: {value}", " ".repeat(6 * depth + 2)));
}
fn condition(terms: &[String]) -> String {
    if terms.len() == 1 {
        terms[0].clone()
    } else {
        format!("({})", terms.join(" AND "))
    }
}
