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

//! Explain a product of a point scan and a grouped hash chain, followed
//! by a parameterized key lookup. Read build sides and slots from the plan.
use super::*;
use sql_types::postgres::identifier::quote;

pub(in crate::session::explain) struct Labels {
    driver: Range,
    probe: Range,
    scans: Vec<Range>,
    target: String,
    seed: String,
    anchor: String,
    fixed: String,
    varying: String,
    lookup: String,
    unique_anchor: bool,
    unique_probe: bool,
}

fn point(
    range: &Range,
    access: &Access<'_>,
    node: &Node,
    output: &str,
    test: &str,
) -> Option<Vec<String>> {
    let Node::Filter { input, predicates } = node else {
        return None;
    };
    if predicates.len() != 1
        || !matches!(
            input.as_ref(),
            Node::Scan {
                access: plan::ScanAccess::Secondary { .. },
                ..
            }
        )
    {
        return None;
    }
    Some(vec![
        range.scan_path(access, input, true, true)?,
        format!("  Output: {output}"),
        format!("  Index Cond: {test}"),
    ])
}

fn unique(r: catalog::Resolver<'_, '_>, q: &Query<'_>, v: &query::Var) -> Option<bool> {
    let RangeTableEntry::Table(t) = q.relations.get(v.relation.0)? else {
        return None;
    };
    r.strict_join_key(t.id, t.only, &[v.catalog_id()?.0]).ok()
}

fn name(
    range: &Range,
    access: &Access<'_>,
    table: &super::super::BindingId,
    index: usize,
) -> Option<String> {
    let binding = access.binding(table).ok()?;
    let column = binding.table.codec().columns().get(index)?;
    Some(format!(
        "{}.{}",
        quote(range.alias.clone()),
        quote(String::from_utf8(column.name.clone()).ok()?)
    ))
}

fn details(title: &str, output: &str, unique: bool) -> Vec<String> {
    let mut lines = vec![title.into(), format!("  Output: {output}")];
    if unique {
        lines.push("  Inner Unique: true".into());
    }
    lines
}

impl Labels {
    pub(in super::super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let path = optimizer::joined_exists::prove(q)?;
        let [a, b] = q.relations.as_slice() else {
            return None;
        };
        let [t] = q.projection.as_slice() else {
            return None;
        };
        let sub = q.subqueries.first()?;
        let query::Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(fixed)),
            ..
        } = &path.anchor
        else {
            return None;
        };
        let query::Predicate::Compare { left, .. } = &path.restriction else {
            return None;
        };
        if fixed.relation.0 != 0 || path.key.relation.0 != 1 || *left != t.expression {
            return None;
        }
        let field = |q: &Query<'_>, v: &query::Var| {
            r.plan_term(None, q, &Expr::Column(ColumnRef::Column(v.clone())), true)
                .ok()
        };
        Some(Self {
            driver: Range::new(a)?,
            probe: Range::new(b)?,
            scans: sub
                .relations
                .iter()
                .map(Range::new)
                .collect::<Option<_>>()?,
            target: r.plan_term(None, q, &t.expression, true).ok()?,
            fixed: field(sub, fixed)?,
            varying: field(sub, &path.key)?,
            lookup: field(q, &path.probe)?,
            unique_anchor: unique(r, sub, fixed)?,
            unique_probe: unique(r, q, &path.probe)?,
            seed: r
                .plan_term(None, q, &Expr::Predicate(Box::new(path.restriction)), true)
                .ok()?,
            anchor: r
                .plan_term(None, sub, &Expr::Predicate(Box::new(path.anchor)), true)
                .ok()?,
        })
    }

    fn hash_chain(
        &self,
        access: &Access<'_>,
        mut node: &Node,
        output: &str,
    ) -> Option<Vec<String>> {
        let mut steps = vec![];
        while let Node::Join {
            outer,
            inner: Inner::Table(probe),
            condition,
            method:
                JoinMethod::HashPairs {
                    keys,
                    build_left: true,
                    widths,
                },
        } = node
        {
            if condition.predicates.len() != 1 || !matches!(condition.output, JoinOutput::Matches) {
                return None;
            }
            let [(a, b)] = keys.as_slice() else {
                return None;
            };
            steps.push((probe, a.0, b.0, *widths));
            node = outer;
        }
        if steps.is_empty() || steps.len() + 1 != self.scans.len() {
            return None;
        }
        steps.reverse();
        let Node::Filter { input, .. } = node else {
            return None;
        };
        let initial = self.scans.first()?;
        let id = ordered::input_name(access, input, steps[0].1)?;
        let join_key = format!("{}.{}", quote(initial.alias.clone()), id);
        let mut fields = format!("{join_key}, {}", self.fixed);
        let mut lines = point(initial, access, node, &fields, &self.anchor)?;
        for (i, (probe, build_slot, slot, widths)) in steps.iter().enumerate() {
            // This rendering applies when the equivalence class is
            // represented by a single key from the first scan.
            if *build_slot != steps[0].1 || *slot >= widths.1 {
                return None;
            }
            let range = &self.scans[i + 1];
            let key = name(range, access, probe, *slot)?;
            let cols = limited::scan_names(access, range, probe, true)?;
            let probe_lines = details(&range.scan(access, probe, true)?, &cols.join(", "), false);
            let mut build = details("Hash", &fields, false);
            child(&mut build, lines);
            if i + 1 == steps.len() {
                fields = output.to_owned();
            } else {
                fields.push_str(&format!(", {key}"));
                if i == 0 {
                    fields.push_str(&format!(", {}", self.varying));
                }
            }
            lines = details("Hash Join", &fields, i == 0 && self.unique_anchor);
            lines.push(format!("  Hash Cond: ({key} = {join_key})"));
            child(&mut lines, probe_lines);
            child(&mut lines, build);
        }
        Some(lines)
    }

    pub(in super::super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let (prefix, probe, lookup) = singleton::nested(node)?;
        let (first, group, product) = singleton::nested(prefix)?;
        if !lookup.lateral
            || lookup.predicates.len() != 1
            || !product.predicates.is_empty()
            || !matches!(lookup.output, JoinOutput::Matches)
            || !matches!(product.output, JoinOutput::Matches)
            || !matches!(
                probe,
                Node::Scan {
                    access: plan::ScanAccess::Secondary {
                        key: plan::IndexSearch::Outer { covered: true, .. },
                        ..
                    },
                    ..
                }
            )
        {
            return None;
        }
        let Node::Aggregate {
            input,
            hashed: true,
            keys,
            expressions,
            ..
        } = project(group)
        else {
            return None;
        };
        let [key] = keys.as_slice() else {
            return None;
        };
        if !matches!(expressions.as_slice(),[plan::AggregateExpr::Dependent(a),plan::AggregateExpr::GroupKey(b)] if a.0==0 && b.0==1 && *b==key.slot)
        {
            return None;
        }
        let output = format!("{}, {}", self.fixed, self.varying);
        let mut grouped = details("HashAggregate", &output, false);
        grouped.push(format!("  Group Key: {}", self.varying));
        child(
            &mut grouped,
            self.hash_chain(access, project(input), &output)?,
        );
        let mut prefix = details(
            "Nested Loop",
            &format!("{}, {}", self.target, self.varying),
            false,
        );
        child(
            &mut prefix,
            point(&self.driver, access, first, &self.target, &self.seed)?,
        );
        child(&mut prefix, preserved::replay(grouped, product.reuse)?);
        let mut result = details("Nested Loop", &self.target, self.unique_probe);
        child(&mut result, prefix);
        let mut tail = details(
            &self.probe.scan_path(access, probe, true, true)?,
            &self.lookup,
            false,
        );
        tail.push(format!(
            "  Index Cond: ({} = {})",
            self.lookup, self.varying
        ));
        child(&mut result, tail);
        Some(result)
    }
}
