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

//! Group key slots still address the original projection after pruning.
use super::{
    base, plan, quote, Access, BindingId, Expr, Inner, InnerReuse, Node, Predicate, Query, Range,
    Source,
};

pub(in super::super) struct Labels {
    ranges: Vec<Range>,
    keys: Vec<(String, String)>,
    conditions: Vec<[String; 2]>,
    having: Option<String>,
    aggregate: bool,
    derived: Option<Vec<String>>,
    outputs: Vec<String>,
    targets: Vec<String>,
    index_condition: Option<String>,
    restriction: Option<String>,
    verbose: bool,
}

// A stored full scan opens one sequential cursor for each selected leaf.
// Display that concatenation in the same order as QueryCursor::Stored.
fn scan(
    lines: &mut Vec<String>,
    prefix: &str,
    access: &Access<'_>,
    id: &BindingId,
    range: &Range,
) -> Option<()> {
    let binding = access.binding(id).ok()?;
    let count = binding.leaves().count();
    if count == 0 {
        return None;
    }
    if count == 1 {
        lines.push(format!("{prefix}->  {}", range.scan(access, id, false)?));
        return Some(());
    }
    lines.push(format!("{prefix}->  Append"));
    for (i, (_, leaf)) in binding.leaves().enumerate() {
        let alias = quote(format!("{}_{}", range.alias, i + 1));
        let name = quote(leaf.name.clone());
        let label = if name == alias {
            name
        } else {
            format!("{name} {alias}")
        };
        lines.push(format!("{prefix}      ->  Seq Scan on {label}"));
    }
    Some(())
}

impl Labels {
    pub(super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
        verbose: bool,
    ) -> Option<Self> {
        let group = q.grouping.as_ref()?;
        let computed = |e: &Expr| matches!(e, Expr::Call { .. });
        let direct_expression = group.keys.iter().any(|k| match &k.expression {
            Expr::OutputRef { index, .. } => q
                .projection
                .get(index.0)
                .is_some_and(|t| computed(&t.expression)),
            e => computed(e),
        });
        let filtered_group = !q.having.is_empty() && matches!(q.filter.as_slice(),
            [Predicate::NullTest { .. }]);
        if group.keys.is_empty()
            || (group.keys.len() < 2
                && q.having.is_empty()
                && q.filter.is_empty()
                && !direct_expression)
            || !group.sets.is_empty()
            || (verbose && q.filter.is_empty())
            || (!q.filter.is_empty()
                && (q.filter.len() != 1 || q.relations.len() != 1 || !q.having.is_empty() && !filtered_group))
            || q.having.len() > 1
            || (q.relations.len() > 1 && (!q.having.is_empty()
                || !q.order.is_empty() && !q.order[0].descending))
            || q.options.distinct
            || q.relations.is_empty()
            || q.relations.len() > 2
        {
            return None;
        }
        let (ranges, derived) = match q.relations.as_slice() {
            [query::RangeTableEntry::Derived { query: child, .. }]
                if child.filter.is_empty() && q.filter.is_empty() =>
            {
                let [entry] = child.relations.as_slice() else {
                    return None;
                };
                let names = child
                    .projection
                    .iter()
                    .map(|t| resolver.plan_term(None, child, &t.expression, true).ok())
                    .collect::<Option<Vec<_>>>()?;
                (vec![Range::new(entry)?], Some(names))
            }
            entries => (
                entries.iter().map(Range::new).collect::<Option<Vec<_>>>()?,
                None,
            ),
        };
        let term = |expr: &Expr, qualified| resolver.plan_term(None, q, expr, qualified).ok();
        let keys = group
            .keys
            .iter()
            .map(|key| {
                let expr = match &key.expression {
                    Expr::OutputRef { index, .. } => &q.projection.get(index.0)?.expression,
                    e => e,
                };
                if !matches!(expr, Expr::Column(_)) && !(ranges.len() == 1 && computed(expr)) {
                    return None;
                }
                let name = if derived.is_some() {
                    resolver.expanded_plan_term(q, expr, true).ok()?
                } else {
                    term(expr, filtered_group)?
                };
                Some((name, term(expr, true)?))
            })
            .collect::<Option<_>>()?;
        let mut conditions = Vec::new();
        if ranges.len() == 2 {
            let Source::Join {
                kind,
                conditions: predicates,
                ..
            } = q.sources.single_root()?
            else {
                return None;
            };
            match kind {
                query::JoinKind::Inner => {
                    for p in predicates {
                        let Predicate::Compare {
                            operator,
                            left,
                            right,
                            ..
                        } = p
                        else {
                            return None;
                        };
                        if codegen::key_comparison(*operator) != Some(query::Comparison::Eq) {
                            return None;
                        }
                        let Expr::Column(query::ColumnRef::Column(a)) = left else {
                            return None;
                        };
                        let Expr::Column(query::ColumnRef::Column(b)) = right else {
                            return None;
                        };
                        if a.relation == b.relation {
                            return None;
                        }
                        let mut pair = [term(left, true)?, term(right, true)?];
                        if a.relation.0 != 0 {
                            pair.swap(0, 1)
                        }
                        conditions.push(pair);
                    }
                }
                query::JoinKind::Left
                    if predicates.is_empty()
                        || matches!(
                            predicates.as_slice(),
                            [Predicate::Truth(Expr::Boolean(true))]
                        ) =>
                {
                    ()
                }
                _ => return None,
            }
        }
        let restriction = if filtered_group {
            Some(term(&Expr::Predicate(Box::new(q.filter[0].clone())), verbose)?)
        } else { None };
        let having = match q.having.first() {
            Some(p) if filtered_group => Some(term(&Expr::Predicate(Box::new(p.clone())), true)?),
            Some(p) => Some(super::super::filter(resolver, q, &ranges[0].alias, p).ok()?),
            None => None,
        };
        let index_condition = match q.filter.as_slice() {
            [] => None,
            _ if filtered_group => None,
            [Predicate::Compare {
                left,
                operator,
                right,
                ..
            }] if codegen::key_comparison(*operator) == Some(query::Comparison::Lt) => Some(
                format!("({} < {})", term(left, verbose)?, term(right, verbose)?),
            ),
            _ => return None,
        };
        let mut targets = Vec::new();
        let mut outputs = Vec::new();
        if verbose || !q.order.is_empty() {
            for t in &q.projection {
                targets.push(term(&t.expression, false)?);
                if verbose {
                    let mut push = |e: &Expr| -> Option<()> {
                        if matches!(e, Expr::Column(_)) {
                            let name = term(e, false)?;
                            if !outputs.contains(&name) {
                                outputs.push(name);
                            }
                        }
                        Some(())
                    };
                    match &t.expression {
                        Expr::Aggregate(a) if a.filter.is_none() && a.order.is_empty() => {
                            for arg in &a.arguments {
                                push(arg)?;
                            }
                        }
                        e => push(e)?,
                    }
                }
            }
            let mut hidden = Vec::new();
            for k in &q.order {
                let e = &k.expression;
                if !matches!(e, Expr::OutputRef { .. })
                    && !q.projection.iter().any(|t| t.expression == *e)
                    && !hidden.contains(&e)
                {
                    hidden.push(e);
                    let label = term(e, false)?;
                    targets.push(if matches!(e, Expr::Call { .. }) {
                        format!("({label})")
                    } else {
                        label
                    });
                }
            }
        }
        Some(Self {
            targets,
            outputs,
            verbose,
            index_condition,
            restriction,
            derived,
            ranges,
            keys,
            conditions,
            having,
            aggregate: q.having.iter().any(|p| p.any_child(Expr::contains_aggregate)) || q
                .projection
                .iter()
                .any(|t| t.expression.contains_aggregate()),
        })
    }

    pub(super) fn render(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        if self.ranges.len() == 1 {
            let mut root = node;
            while let Node::Projection { input, .. } = root {
                root = input;
            }
            if let Node::Sort {
                input,
                keys,
                presorted: 0,
                ..
            } = root
            {
                let mut child = &**input;
                while let Node::Projection { input, .. } = child {
                    child = input;
                }
                let mut lines = self.group_scan(access, child)?;
                let first = lines.first_mut()?;
                *first = format!("->  {first}");
                let labels = super::ordered::Labels::keys(&self.targets, keys)?;
                let mut result = vec!["Sort".to_owned(), format!("  Sort Key: {labels}")];
                for (i, line) in lines.iter().enumerate() {
                    result.push(format!("{}{line}", if i == 0 { "  " } else { "      " }));
                }
                return Some(result);
            }
            if self.having.is_some() || matches!(root, Node::Aggregate { hashed: false, .. }) {
                return self.group_scan(access, root);
            }
            if self.index_condition.is_some() || self.derived.is_some() {
                return None;
            }
        }
        if self.ranges.len() == 2 && matches!(node, Node::Aggregate { hashed: false, .. }) {
            return self.merge_group(access, node);
        }
        let Node::Aggregate {
            hashed: true,
            keys,
            input,
            sets,
            ..
        } = node
        else {
            return None;
        };
        if !sets.is_empty() || keys.is_empty() {
            return None;
        }
        let mut source = &**input;
        while let Node::Projection { input, .. } = source {
            source = input;
        }
        let qualified =
            self.ranges.len() > 1 || access.binding(base(source)?).ok()?.leaves().count() > 1;
        let labels = keys
            .iter()
            .map(|key| {
                let (plain, full) = self.keys.get(key.slot.0)?;
                Some(if qualified {
                    full.as_str()
                } else {
                    plain.as_str()
                })
            })
            .collect::<Option<Vec<_>>>()?;
        let mut lines = vec![
            "HashAggregate".into(),
            format!("  Group Key: {}", labels.join(", ")),
        ];
        match self.ranges.as_slice() {
            [range] => scan(&mut lines, "  ", access, base(source)?, range)?,
            [left, right] => {
                let Node::Join {
                    outer,
                    inner: Inner::Table(rhs),
                    method,
                    condition,
                } = source
                else {
                    return None;
                };
                let sides = [(base(outer)?, left), (rhs, right)];
                match method {
                    plan::JoinMethod::HashPairs {
                        build_left, keys, ..
                    } if matches!(condition.output, plan::JoinOutput::Matches)
                        && keys.len() == self.conditions.len() =>
                    {
                        let probe = usize::from(*build_left);
                        let build = 1 - probe;
                        let mut terms = self
                            .conditions
                            .iter()
                            .map(|pair| format!("({} = {})", pair[probe], pair[build]))
                            .collect::<Vec<_>>();
                        let label = if terms.len() == 1 {
                            terms.pop()?
                        } else {
                            format!("({})", terms.join(" AND "))
                        };
                        lines.push("  ->  Hash Join".into());
                        lines.push(format!("        Hash Cond: {label}"));
                        scan(
                            &mut lines,
                            "        ",
                            access,
                            sides[probe].0,
                            sides[probe].1,
                        )?;
                        lines.push("        ->  Hash".into());
                        scan(
                            &mut lines,
                            "              ",
                            access,
                            sides[build].0,
                            sides[build].1,
                        )?;
                    }
                    plan::JoinMethod::NestedLoop { probe: None }
                        if matches!(condition.output, plan::JoinOutput::PreserveLeft { .. })
                            && self.conditions.is_empty() =>
                    {
                        lines.push("  ->  Nested Loop Left Join".into());
                        scan(&mut lines, "        ", access, sides[0].0, left)?;
                        let prefix = if condition.reuse == InnerReuse::Materialize {
                            lines.push("        ->  Materialize".into());
                            "              "
                        } else {
                            "        "
                        };
                        scan(&mut lines, prefix, access, rhs, right)?;
                    }
                    _ => return None,
                }
            }
            _ => return None,
        }
        Some(lines)
    }
}

impl Labels {
    fn merge_group(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::Aggregate {
            hashed: false,
            keys,
            input,
            sets,
            ..
        } = node
        else {
            return None;
        };
        if !sets.is_empty() || keys.is_empty() {
            return None;
        }
        let mut source = &**input;
        let sort = if let Node::Sort {
            keys,
            presorted,
            input,
            ..
        } = source
        {
            source = input;
            Some((keys, *presorted))
        } else {
            None
        };
        let projection = match source {
            Node::Projection {
                expressions: plan::Projection::Expressions { items, .. },
                ..
            } => Some(items),
            _ => None,
        };
        while let Node::Projection { input, .. } = source {
            source = input;
        }
        if let Node::Join {
            outer,
            inner: Inner::Query(rhs),
            method: plan::JoinMethod::MergeDescending { .. },
            ..
        } = source
        {
            use super::joins::child;
            let Node::Aggregate { expressions, .. } = node else {
                return None;
            };
            let Node::Aggregate {
                hashed: false,
                input: scan,
                expressions: local,
                keys: partial_keys,
                ..
            } = &**outer
            else {
                return None;
            };
            if !matches!(expressions.last(), Some(plan::AggregateExpr::Call(c)) if c.is_combine())
                || !matches!(local.last(),Some(plan::AggregateExpr::Call(c)) if c.is_partial())
                || partial_keys.len() != 1
            {
                return None;
            }
            let [[left, right]] = self.conditions.as_slice() else {
                return None;
            };
            let (order, prefix) = sort?;
            let groups = keys
                .iter()
                .map(|k| self.keys.get(k.slot.0).map(|t| t.1.clone()))
                .collect::<Option<Vec<_>>>()?;
            let targets = self.keys.iter().map(|t| t.1.clone()).collect::<Vec<_>>();
            let Node::Sort {
                input: driver,
                keys: order_left,
                ..
            } = &rhs.root
            else {
                return None;
            };
            let [driver_key] = order_left.as_slice() else {
                return None;
            };
            let mut partial = vec![
                "Partial GroupAggregate".into(),
                format!("  Group Key: {right}"),
            ];
            child(
                &mut partial,
                vec![self.ranges[1].path(access, scan, false)?],
            );
            let mut sorted = vec![
                "Sort".into(),
                format!(
                    "  Sort Key: {}",
                    super::ordered::Labels::keys(
                        std::slice::from_ref(left),
                        &[plan::SortKey {
                            slot: scalar::InputSlot(0),
                            ..*driver_key
                        }]
                    )?
                ),
            ];
            child(
                &mut sorted,
                vec![self.ranges[0].path(access, driver, false)?],
            );
            let mut merge = vec![
                "Merge Join".into(),
                format!("  Merge Cond: ({right} = {left})"),
            ];
            child(&mut merge, partial);
            child(&mut merge, sorted);
            let mut finish = vec![
                if prefix == 0 {
                    "Sort"
                } else {
                    "Incremental Sort"
                }
                .into(),
                format!(
                    "  Sort Key: {}",
                    super::ordered::Labels::keys(&targets, order)?
                ),
            ];
            if prefix != 0 {
                finish.push(format!(
                    "  Presorted Key: {}",
                    groups.get(..prefix)?.join(", ")
                ));
            }
            child(&mut finish, merge);
            let mut lines = vec![
                "Finalize GroupAggregate".into(),
                format!("  Group Key: {}", groups.join(", ")),
            ];
            child(&mut lines, finish);
            return Some(lines);
        }
        let Node::Join {
            outer,
            inner: Inner::Query(rhs),
            method: plan::JoinMethod::Merge { keys: pairs },
            condition,
        } = source
        else {
            return None;
        };
        if pairs.len() != self.conditions.len()
            || !matches!(condition.output, plan::JoinOutput::Matches)
        {
            return None;
        }
        let groups = keys
            .iter()
            .map(|k| Some(self.keys.get(k.slot.0)?.1.as_str()))
            .collect::<Option<Vec<_>>>()?;
        let mut inputs = Vec::new();
        let mut labels = Vec::new();
        let mut fields = Vec::new();
        for (i, child) in [outer.as_ref(), &rhs.root].into_iter().enumerate() {
            let range = &self.ranges[i];
            let (scan, sort) = match child {
                Node::Sort {
                    input,
                    keys,
                    presorted,
                    ..
                } => (input.as_ref(), Some((keys, *presorted))),
                _ => (child, None),
            };
            let Node::Scan { table, .. } = scan else {
                return None;
            };
            let relation = access.binding(table).ok()?;
            let name = |slot: scalar::InputSlot| {
                let col = relation.table.codec().columns().get(slot.0)?;
                Some(format!(
                    "{}.{}",
                    quote(range.alias.clone()),
                    quote(String::from_utf8(col.name.clone()).ok()?)
                ))
            };
            for slot in 0..relation.table.codec().columns().len() {
                fields.push(name(scalar::InputSlot(slot))?);
            }
            // The left layout can include system columns after the stored
            // fields. Count them before looking up a right-side projection.
            if i == 0 {
                if let Node::Sort { input_layout, .. } = child {
                    fields.resize(input_layout.len(), String::new());
                }
            }
            labels.push(
                pairs
                    .iter()
                    .map(|(l, r)| name(if i == 0 { *l } else { *r }))
                    .collect::<Option<Vec<_>>>()?,
            );
            let pad = if let Some((keys, prefix)) = sort {
                let names = keys
                    .iter()
                    .map(|k| name(k.slot))
                    .collect::<Option<Vec<_>>>()?;
                let sort = if prefix > 0 {
                    "Incremental Sort"
                } else {
                    "Sort"
                };
                inputs.push(format!("        ->  {sort}"));
                inputs.push(format!("              Sort Key: {}", names.join(", ")));
                if prefix > 0 {
                    inputs.push(format!(
                        "              Presorted Key: {}",
                        names.get(..prefix)?.join(", ")
                    ));
                }
                "              "
            } else {
                "        "
            };
            inputs.push(format!("{pad}->  {}", range.path(access, scan, false)?));
            if matches!(
                scan,
                Node::Scan {
                    access: plan::ScanAccess::Table(_),
                    ..
                }
            ) && access
                .settings
                .is_some_and(|(_, s)| !s.boolean(variables::Key::EnableSeqscan))
            {
                inputs.push(format!("{pad}      Disabled: true"));
            }
        }
        let terms = labels[0]
            .iter()
            .zip(&labels[1])
            .map(|(l, r)| format!("({l} = {r})"))
            .collect::<Vec<_>>();
        let kind = if self.aggregate {
            "GroupAggregate"
        } else {
            "Group"
        };
        let mut lines = vec![
            kind.to_owned(),
            format!("  Group Key: {}", groups.join(", ")),
        ];
        let pad = if let Some((keys, prefix)) = sort {
            let names = keys
                .iter()
                .map(|k| {
                    let slot = match projection {
                        Some(items) => match items.get(k.slot.0)? {
                            plan::ProjectionItem::Forward(slot) => slot.0,
                            _ => return None,
                        },
                        None => k.slot.0,
                    };
                    fields.get(slot).cloned()
                })
                .collect::<Option<Vec<_>>>()?;
            let kind = if prefix > 0 {
                "Incremental Sort"
            } else {
                "Sort"
            };
            lines.push(format!("  ->  {kind}"));
            lines.push(format!("        Sort Key: {}", names.join(", ")));
            if prefix > 0 {
                lines.push(format!(
                    "        Presorted Key: {}",
                    names.get(..prefix)?.join(", ")
                ));
            }
            "      "
        } else {
            ""
        };
        let cond = if terms.len() == 1 {
            terms[0].clone()
        } else {
            format!("({})", terms.join(" AND "))
        };
        lines.push(format!("{pad}  ->  Merge Join"));
        lines.push(format!("{pad}        Merge Cond: {cond}"));
        lines.extend(inputs.into_iter().map(|line| format!("{pad}{line}")));
        Some(lines)
    }

    fn group_scan(&self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let mut filter = None;
        let node = if let Node::Filter { input, predicates } = node {
            if predicates.len() != 1 {
                return None;
            }
            filter = Some(self.having.as_ref()?);
            &**input
        } else {
            node
        };
        let Node::Aggregate {
            input,
            keys,
            hashed,
            sets,
            ..
        } = node
        else {
            return None;
        };
        if !sets.is_empty() || keys.is_empty() {
            return None;
        }
        let kind = if *hashed {
            "HashAggregate"
        } else if self.aggregate {
            "GroupAggregate"
        } else {
            "Group"
        };
        let mut lines = vec![kind.to_string()];
        if self.verbose {
            lines.push(format!("  Output: {}", self.targets.join(", ")));
        }
        let names = self
            .keys
            .iter()
            .map(|p| {
                let name = if self.verbose { &p.1 } else { &p.0 };
                if !hashed && name.starts_with('(') {
                    format!("({name})")
                } else {
                    name.clone()
                }
            })
            .collect::<Vec<_>>();
        let pushed = filter.is_none() && self.having.is_some();
        if !pushed {
            let labels = keys
                .iter()
                .map(|key| names.get(key.slot.0).map(String::as_str))
                .collect::<Option<Vec<_>>>()?;
            lines.push(format!("  Group Key: {}", labels.join(", ")));
        }
        if let Some(label) = filter {
            lines.push(format!("  Filter: {label}"));
        }
        let mut source = &**input;
        if self.derived.is_some() {
            while let Node::Projection { input, .. } = source {
                source = input;
            }
        }
        let names = self.derived.as_ref().unwrap_or(&names);
        let (mut scan, pad) = match source {
            Node::Sort {
                input,
                keys,
                presorted,
                ..
            } => {
                let kind = if *presorted > 0 {
                    "Incremental Sort"
                } else {
                    "Sort"
                };
                // Functional dependencies and aggregate-local ordering can
                // introduce additional physical keys after binding.
                let physical;
                let names = if keys.iter().any(|k| k.slot.0 >= names.len()) {
                    physical = super::ordered::input_names(access, input, keys)?;
                    &physical
                } else {
                    names
                };
                lines.push(format!("  ->  {kind}"));
                lines.push(format!(
                    "        Sort Key: {}",
                    super::ordered::Labels::keys(&names, keys)?
                ));
                if *presorted > 0 {
                    lines.push(format!(
                        "        Presorted Key: {}",
                        super::ordered::Labels::keys(&names, keys.get(..*presorted)?)?
                    ));
                }
                (&**input, "        ")
            }
            _ => (&**input, "  "),
        };
        while let Node::Projection { input, .. } = scan {
            scan = input;
        }
        if pushed {
            let Node::Filter { input, predicates } = scan else {
                return None;
            };
            if predicates.len() != 1 {
                return None;
            }
            scan = input;
        }
        if self.restriction.is_some() {
            let Node::Filter {input, predicates} = scan else {return None};
            if predicates.len()!=1 {return None}
            scan=input;
        }
        let name = if self.index_condition.is_some() {
            if let Node::Filter { input, predicates } = scan {
                if predicates.len() != 1 {
                    return None;
                }
                scan = input;
            }
            match scan {
                Node::Scan {
                    table,
                    access:
                        plan::ScanAccess::Secondary {
                            index,
                            key: plan::IndexSearch::SignedRange { .. },
                        },
                } => {
                    let binding = access.binding(table).ok()?;
                    let (_, leaf) = binding.leaves().next()?;
                    let index = leaf.logical_indexes().find(|i| i.oid == *index)?;
                    let name = quote(String::from_utf8(index.name.to_vec()).ok()?);
                    format!(
                        "Index Scan using {name} on {}",
                        self.ranges[0].relation(access, table, self.verbose)?
                    )
                }
                Node::Scan {
                    access:
                        plan::ScanAccess::Secondary {
                            key: plan::IndexSearch::Tuple(t),
                            ..
                        },
                    ..
                } if t.comparison == query::Comparison::Lt => {
                    self.ranges[0].scan_path(access, scan, self.verbose, true)?
                }
                _ => return None,
            }
        } else {
            self.ranges[0].path(access, scan, self.verbose)?
        };
        lines.push(format!("{pad}->  {name}"));
        if self.verbose {
            lines.push(format!("{pad}      Output: {}", self.outputs.join(", ")));
        }
        if let Some(cond) = &self.restriction {
            lines.push(format!("{pad}      Filter: {cond}"));
        }
        if let Some(cond) = &self.index_condition {
            lines.push(format!("{pad}      Index Cond: {cond}"));
        }
        if pushed {
            lines.push(format!("{pad}      Filter: {}", self.having.as_ref()?));
        }
        Some(lines)
    }
}
