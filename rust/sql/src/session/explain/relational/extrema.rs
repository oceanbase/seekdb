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

//! Display a physical one-row index probe using the original aggregate key.
use super::{plan, quote, Access, Expr, Node, Query, Range, ScanAccess};
const OUTPUT: &str = "(InitPlan minmax_1).col1";
pub(super) struct Probe {
    parent: Range,
    source: Range,
    labels: Labels,
    filter: String,
}

impl Probe {
    pub(super) fn capture(resolver: catalog::Resolver<'_, '_>, q: &Query<'_>, verbose: bool) -> Option<Self> {
        if verbose || !q.filter.is_empty() || q.subqueries.len() != 1 { return None; }
        let [outer] = q.relations.as_slice() else { return None };
        let child = q.subqueries.first()?;
        let [inner] = child.relations.as_slice() else { return None };
        let [predicate] = child.filter.as_slice() else { return None };
        let expr = Expr::Predicate(Box::new(predicate.clone()));
        Some(Self {
            parent: Range::new(outer)?,
            source: Range::new(inner)?,
            labels: Labels::capture(resolver, child)?,
            filter: resolver.plan_term(Some(q), child, &expr, false).ok()?,
        })
    }

    pub(super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::ScalarApply { outer, probes } = node else { return None };
        let Node::Scan { table, access: ScanAccess::Table(_) } = &**outer else { return None };
        let [probe] = probes.as_slice() else { return None };
        if probe.independent { return None; }
        let inner = self.labels.render(access, &self.source, &probe.input, &[self.filter])?;
        let mut lines = vec![self.parent.scan(access, table, false)?, "  SubPlan expr_1".into()];
        lines.extend(inner.into_iter().enumerate().map(|(i, line)| {
            let pad = if i == 0 { "    ->  " } else { "        " };
            format!("{pad}{line}")
        }));
        Some(lines)
    }
}

pub(super) struct Labels {
    key: String,
    aggregate_keys: Vec<String>,
    order: Vec<String>,
}
impl Labels {
    pub(super) fn capture(resolver: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let target = &q.projection.first()?.expression;
        let Expr::Aggregate(agg) = target else {
            return None;
        };
        let [arg] = &agg.arguments[..] else {
            return None;
        };
        let term = |e| resolver.plan_term(None, q, e, false).ok();
        let key = term(arg).or_else(|| super::integer(arg)).or_else(|| {
            crate::select::constant_value(arg)
                .filter(|v| v.is_null())
                .map(|_| "NULL".to_owned())
        })?;
        let mut order = vec![];
        for k in &q.order {
            let e = if let Expr::OutputRef { index, .. } = &k.expression {
                &q.projection.get(index.0)?.expression
            } else {
                &k.expression
            };
            let label = if e == target {
                OUTPUT.into()
            } else if e.contains_aggregate() {
                term(e)?.replace(&term(target)?, OUTPUT)
            } else {
                term(e)?
            };
            order.push(label);
        }
        let aggregate_keys = q.projection.iter().filter_map(|item| {
            let Expr::Aggregate(agg) = &item.expression else { return None };
            let [arg] = agg.arguments.as_slice() else { return None };
            term(arg)
        }).collect();
        Some(Self { key, aggregate_keys, order })
    }

    pub(super) fn render(
        &self,
        access: &Access<'_>,
        source: &Range,
        mut node: &Node,
        filters: &[String],
    ) -> Option<Vec<String>> {
        if let Some(lines) = self.inherited(access, source, node) {
            return Some(lines);
        }
        let mut head = vec![];
        let mut result = String::from("Result");
        match node {
            Node::Sort { input, keys, .. } if keys.len() == self.order.len() => {
                let keys = keys
                    .iter()
                    .zip(&self.order)
                    .map(|(k, label)| {
                        let direction = if k.descending { " DESC" } else { "" };
                        let nulls = match (k.descending, k.nulls_first) {
                            (true, false) => " NULLS LAST",
                            (false, true) => " NULLS FIRST",
                            _ => "",
                        };
                        format!("({label}){direction}{nulls}")
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                head.extend(["Sort".into(), format!("  Sort Key: {keys}")]);
                node = input;
            }
            Node::Aggregate {
                input,
                hashed: true,
                keys,
                ..
            } if keys.len() == 1 => {
                head.extend(["HashAggregate".into(), format!("  Group Key: {OUTPUT}")]);
                node = input;
            }
            _ => {}
        }
        while let Node::Projection { input, .. } = node {
            node = input;
        }
        let project = if let Node::ProjectSet { input, .. } = node {
            node = input;
            true
        } else {
            false
        };
        while let Node::Projection { input, .. } = node {
            node = input;
        }
        let Node::ScalarSubquery { input, .. } = node else {
            return None;
        };
        let Node::Limit {
            input,
            count: 1,
            offset: 0,
        } = &**input
        else {
            return None;
        };
        if let Node::Projection {
            input,
            expressions: plan::Projection::Expressions { items, .. },
        } = &**input
        {
            if let [plan::ProjectionItem::Forward(_)] = items.as_slice() {
                let Node::Filter { input, predicates } = &**input else { return None };
                let Node::BindOuter { input } = &**input else { return None };
                let Node::Scan { table, access: ScanAccess::Table(_) } = &**input else { return None };
                let [term] = filters else { return None };
                if predicates.len() != 2 || project { return None; }
                let relation = source.scan(access, table, false)?;
                let mut tail = vec!["Result".to_owned(), "  Replaces: MinMaxAggregate".to_owned()];
                if head.is_empty() {
                    head.append(&mut tail);
                } else {
                    tail = vec!["  ->  Result".into(), "        Replaces: MinMaxAggregate".into()];
                }
                head.extend([
                    "  InitPlan minmax_1".into(),
                    "    ->  Limit".into(),
                    format!("          ->  {relation}"),
                    format!("                Filter: (({} IS NOT NULL) AND {term})", self.key),
                ]);
                head.extend(tail);
                return Some(head);
            }
            let [plan::ProjectionItem::Constant(value)] = items.as_slice() else {
                return None;
            };
            if !head.is_empty() || project || !filters.is_empty() {
                return None;
            }
            let mut lines = vec![
                "Result".into(),
                "  Replaces: MinMaxAggregate".into(),
                "  InitPlan minmax_1".into(),
                "    ->  Limit".into(),
            ];
            if value.is_null() {
                let Node::Filter { input, predicates } = &**input else {
                    return None;
                };
                let [guard] = predicates.as_slice() else {
                    return None;
                };
                if !matches!(guard.kind(),scalar::PhysicalExprKind::Constant(v) if v.truth().ok()==Some(scalar::Truth::False))
                {
                    return None;
                }
                let ty = if let Node::ScalarSubquery { result_type, .. } = node {
                    result_type.oid()
                } else {
                    return None;
                };
                let name = access.resolver().ok()?.format_type(ty, None).ok()?;
                lines.push("          ->  Result".into());
                lines.push(format!(
                    "                One-Time Filter: (NULL::{name} IS NOT NULL)"
                ));
                lines.push(format!(
                    "                ->  {}",
                    source.path(access, input, false)?
                ));
            } else {
                lines.push(format!(
                    "          ->  {}",
                    source.path(access, input, false)?
                ));
            }
            return Some(lines);
        }
        let Node::Scan {
            table,
            access:
                ScanAccess::Secondary {
                    index,
                    key: plan::IndexSearch::Endpoint(bounds),
                },
        } = &**input
        else {
            return None;
        };
        let binding = access.binding(table).ok()?;
        let (_, leaf) = binding.leaves().next()?;
        let meta = leaf.logical_indexes().find(|i| i.oid == *index)?;
        let name = quote(String::from_utf8(meta.name.to_vec()).ok()?);
        let relation = source.relation(access, table, false)?;
        let direction = if bounds.reverse { " Backward" } else { "" };
        let mut terms = filters.to_owned();
        if bounds.prefix.len() > terms.len() {
            return None;
        }
        terms.insert(bounds.prefix.len(), format!("({} IS NOT NULL)", self.key));
        let condition = if terms.len() == 1 {
            terms.pop()?
        } else {
            format!("({})", terms.join(" AND "))
        };
        let mut tail = vec![];
        if project && head.is_empty() {
            return None;
        }
        if !head.is_empty() {
            if project {
                tail.push("  ->  ProjectSet".into());
                result = format!("        ->  {result}");
            } else {
                result = format!("  ->  {result}");
            }
        }
        let indent = " ".repeat(result.len() - "Result".len() + 2);
        tail.extend([result, format!("{indent}Replaces: MinMaxAggregate")]);
        if head.is_empty() {
            head.append(&mut tail);
        }
        head.extend([
            "  InitPlan minmax_1".into(),
            "    ->  Limit".into(),
            format!("          ->  Index Only Scan{direction} using {name} on {relation}"),
            format!("                Index Cond: {condition}"),
        ]);
        head.extend(tail);
        Some(head)
    }
}

impl Labels {
    fn inherited(&self, access: &Access<'_>, source: &Range, mut node: &Node) -> Option<Vec<String>> {
        use sql_types::postgres::identifier::unique;
        let mut lines = Vec::new();
        let mut tail = Vec::new();
        if let Node::Distinct { input, .. } = node {
            let Node::Sort { keys, input, .. } = &**input else { return None };
            let labels = keys.iter().map(|k| format!("((InitPlan minmax_{}).col1)", k.slot.0 + 1))
                .collect::<Vec<_>>();
            lines.push("Unique".to_owned());
            tail.extend(["  ->  Sort".into(), format!("        Sort Key: {}", labels.join(", ")),
                "        ->  Result".into(), "              Replaces: MinMaxAggregate".into()]);
            node = input;
        } else {
            lines.extend(["Result".into(), "  Replaces: MinMaxAggregate".into()]);
        }
        while let Node::Projection { input, .. } = node { node = input; }
        let Node::ScalarApply { outer, probes } = node else { return None };
        if !matches!(&**outer, Node::OneRow) || probes.len() != self.aggregate_keys.len() {
            return None;
        }
        let mut names = std::collections::BTreeSet::new();
        for (i, (probe, key)) in probes.iter().zip(&self.aggregate_keys).enumerate() {
            let Node::Limit { input, offset: 0, count: 1 } = &probe.input else { return None };
            let Node::MergeAppend { keys, .. } = &**input else { return None };
            let [sort] = keys.as_slice() else { return None };
            let direction = if sort.descending { " DESC" } else { "" };
            let parent = quote(unique(&source.alias, &mut names));
            lines.extend([
                format!("  InitPlan minmax_{}", i + 1),
                "    ->  Limit".to_owned(),
                "          ->  Merge Append".to_owned(),
                format!("                Sort Key: {parent}.{key}{direction}"),
            ]);
            // The executor implements a multi-way merge as a balanced tree.
            let mut pending = vec![&**input];
            while let Some(child) = pending.pop() {
                if let Node::MergeAppend { children, .. } = child {
                    pending.push(&children[1]);
                    pending.push(&children[0]);
                    continue;
                }
                let Node::Scan { table, access: ScanAccess::Secondary {
                    index, key: plan::IndexSearch::Endpoint(bounds),
                } } = child else { return None };
                let binding = access.binding(table).ok()?;
                let (_, leaf) = binding.leaves().next()?;
                let meta = leaf.logical_indexes().find(|i| i.oid == *index)?;
                let index = quote(String::from_utf8(meta.name.to_vec()).ok()?);
                let range = Range { alias: unique(&source.alias, &mut names), schema: source.schema.clone() };
                let relation = range.relation(access, table, false)?;
                let backward = if bounds.reverse ^ bounds.descending { " Backward" } else { "" };
                lines.push(format!("                ->  Index Only Scan{backward} using {index} on {relation}"));
                if !meta.partial {
                    lines.push(format!("                      Index Cond: ({key} IS NOT NULL)"));
                }
            }
        }
        lines.extend(tail);
        Some(lines)
    }
}
