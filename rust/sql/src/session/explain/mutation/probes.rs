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

//! MERGE evaluates ON predicates, WHEN predicates and row assignments
//! against different scopes. Preserve these owners when describing a
//! scalar apply over a hash join, including nested record projections.
use super::super::relational::Node;
use super::*;
use executor::plan::{Inner, JoinMethod, ProbeKind, ScalarProbe};
use query::{Function, Query, RangeTableEntry};
use std::collections::BTreeSet;

type Probe = ScalarProbe<crate::rows::BindingId, catalog::Oid>;
struct Aggregate {
    index: usize,
    number: usize,
    plan: ReturningSubplan,
}
struct Assignment {
    index: usize,
    output: Vec<String>,
    nested: Vec<Aggregate>,
}
pub(super) struct Terms {
    target: (catalog::Oid, String),
    source: (catalog::Oid, String),
    key_width: usize,
    left: Vec<String>,
    right: Vec<String>,
    equality: String,
    residual: Vec<String>,
    on: Vec<Aggregate>,
    guards: Vec<Aggregate>,
    assignments: Vec<Assignment>,
}
struct Names<'a, 'b> {
    resolver: Resolver<'a, 'b>,
    aliases: BTreeSet<String>,
    next: usize,
}
impl Names<'_, '_> {
    fn aggregate(&mut self, parents: &[&Query<'_>], index: usize) -> Option<Aggregate> {
        let q = parents.last()?.subqueries.get(index)?;
        let [RangeTableEntry::Table(r)] = q.relations.as_slice() else {
            return None;
        };
        let [target] = q.projection.as_slice() else {
            return None;
        };
        if !target.expression.contains_aggregate()
            || !q.having.is_empty()
            || !q.subqueries.is_empty()
        {
            return None;
        }
        let base = self
            .resolver
            .stored_relation(r)
            .ok()?
            .open_for_scan()
            .ok()?;
        let raw = std::str::from_utf8(q.relations[0].visible_name()).ok()?;
        let mut label = raw.to_owned();
        let mut suffix = 0;
        while !self.aliases.insert(label.clone()) {
            suffix += 1;
            label = format!("{raw}_{suffix}");
        }
        let alias = quote(label);
        let fields = self.resolver.plan_attributes(r.id).ok()?;
        let (aggregate, filter) = self
            .resolver
            .scan_aggregate(parents, q, &target.expression, &alias, &fields)
            .ok()?;
        let filter = if q.filter.len() > 1 { format!("({filter})") } else { filter };
        let columns = fields
            .iter()
            .map(|name| format!("{alias}.{name}"))
            .collect::<Vec<_>>()
            .join(", ");
        let plan = ReturningSubplan::ScanAggregate {
            oid: r.id,
            slot: None,
            name: ident(&r.name).ok()?,
            qualified: relation(&base, true),
            alias,
            columns,
            filter,
            aggregate,
        };
        self.next += 1;
        Some(Aggregate {
            index,
            number: self.next,
            plan,
        })
    }
}

impl Terms {
    pub(super) fn capture(
        resolver: Resolver<'_, '_>,
        q: &Query<'_>,
        on_terms: usize,
    ) -> Option<Box<Self>> {
        if on_terms == 0 || q.subqueries.is_empty() || on_terms > q.filter.len() {
            return None;
        }
        let [RangeTableEntry::Table(t), RangeTableEntry::Table(s)] = q.relations.as_slice() else {
            return None;
        };
        let names = q
            .relations
            .iter()
            .map(|r| {
                std::str::from_utf8(r.visible_name())
                    .ok()
                    .map(str::to_owned)
            })
            .collect::<Option<Vec<_>>>()?;
        let target = (t.id, quote(names[0].clone()));
        let source = (s.id, quote(names[1].clone()));
        let mut ids = Names {
            resolver,
            aliases: names.into_iter().collect(),
            next: 0,
        };
        let mut on = Vec::new();
        let mut guards = Vec::new();
        let mut assignments = Vec::new();
        let mut equality = None;
        let mut residual = Vec::new();
        let base = resolver.stored_relation(t).ok()?.open_for_scan().ok()?;
        let mut left = row_identity(&base, &target.1).ok()?;
        let key_width = left.len();
        let mut right = Vec::new();
        let term = |expr| resolver.plan_term(None, q, expr, true).ok();
        for p in &q.filter[..on_terms] {
            let Predicate::Compare {
                left: l,
                right: r,
                operator,
                ..
            } = p
            else {
                return None;
            };
            let cmp = codegen::key_comparison(*operator)?;
            let Expr::Column(ColumnRef::Column(v)) = l else {
                return None;
            };
            if v.relation.0 != 0 {
                return None;
            }
            let name = term(l)?;
            if !left.contains(&name) {
                left.push(name.clone());
            }
            match r {
                Expr::Column(ColumnRef::Column(v))
                    if v.relation.0 == 1 && cmp == Comparison::Eq && equality.is_none() =>
                {
                    equality = Some(format!("({name} = {})", term(r)?));
                }
                Expr::Subquery { index, .. } => {
                    let plan = ids.aggregate(&[q], *index)?;
                    residual.push(format!(
                        "({name} {} (SubPlan expr_{}))",
                        cmp.symbol(),
                        plan.number
                    ));
                    on.push(plan);
                }
                _ => return None,
            }
        }
        for item in q.projection.iter().skip(1) {
            let Expr::Subquery { index, .. } = item.expression else {
                return None;
            };
            let child = q.subqueries.get(index)?;
            if !child.relations.is_empty() || !child.filter.is_empty() {
                return None;
            }
            let [item] = child.projection.as_slice() else {
                return None;
            };
            let Expr::Call {
                function: Function::Record,
                operands,
                ..
            } = &item.expression
            else {
                return None;
            };
            let mut output = Vec::new();
            let mut nested = Vec::new();
            for value in operands {
                if let Expr::Subquery { index, .. } = value {
                    let plan = ids.aggregate(&[q, child], *index)?;
                    output.push(format!("(InitPlan expr_{}).col1", plan.number));
                    nested.push(plan);
                } else {
                    output.push(resolver.plan_term(Some(q), child, value, true).ok()?);
                }
            }
            assignments.push(Assignment {
                index,
                output,
                nested,
            });
        }
        for p in &q.filter[on_terms..] {
            let Predicate::Compare {
                right: Expr::Subquery { index, .. },
                ..
            } = p
            else {
                return None;
            };
            guards.push(ids.aggregate(&[q], *index)?);
        }
        // References from correlated scans are in the outer join's scope.
        let mut columns = BTreeSet::new();
        fn collect(q: &Query<'_>, depth: usize, cols: &mut BTreeSet<u64>) {
            let mut visit = |v: query::Var, level| {
                if level == depth && v.relation.0 == 1 {
                    if let Some(id) = v.catalog_id() {
                        cols.insert(id.0);
                    }
                }
                None
            };
            for item in &q.projection {
                item.expression.clone().substitute_columns(&mut visit);
            }
            for p in &q.filter {
                p.clone().substitute_columns(&mut visit);
            }
            for child in &q.subqueries {
                collect(child, depth + 1, cols);
            }
        }
        collect(q, 0, &mut columns);
        let table = resolver.stored_relation(s).ok()?.open_for_scan().ok()?;
        for c in table
            .codec()
            .columns()
            .iter()
            .filter(|c| columns.contains(&c.id))
        {
            right.push(qualified(&source.1, ident(&c.name).ok()?));
        }
        extend_fields(&mut right, row_identity(&table, &source.1).ok()?);
        Some(Box::new(Self {
            target,
            source,
            key_width,
            left,
            right,
            equality: equality?,
            residual,
            on,
            guards,
            assignments,
        }))
    }

    pub(super) fn render(&self, access: &Access<'_>, root: &Node, verbose: bool) -> Option<Tree> {
        let mut node = root;
        while let Some(next) = node.unary_input() {
            node = next;
        }
        let Node::ScalarApply { outer, probes } = node else {
            return None;
        };
        let Node::Join {
            outer,
            inner: Inner::Table(rhs),
            method: JoinMethod::Hash { .. },
            ..
        } = outer.as_ref()
        else {
            return None;
        };
        let Node::Scan { table: lhs, .. } = outer.as_ref() else {
            return None;
        };
        if probes.len() != self.on.len() + self.assignments.len() + self.guards.len() {
            return None;
        }
        let label = |id: &crate::rows::BindingId, (oid, alias): &(catalog::Oid, String)| {
            let binding = access.binding(id).ok()?;
            let mut members = binding.leaves();
            let (_, table) = members.next()?;
            if table.oid() != *oid || members.next().is_some() {
                return None;
            }
            let mut label = relation(table, verbose);
            if quote(table.name.clone()) != *alias {
                label.push(' ');
                label.push_str(alias);
            }
            Some(label)
        };
        let target = label(lhs, &self.target)?;
        let source = label(rhs, &self.source)?;
        let mut root = Tree::node(format!("Merge on {target}"));
        let mut join = Tree::node("Hash Join");
        let mut left = Tree::node(format!("Seq Scan on {target}"));
        let mut hash = Tree::node("Hash");
        let mut right = Tree::node(format!("Seq Scan on {source}"));
        if verbose {
            let output = self.right.join(", ");
            let mut fields = self.left[..self.key_width].to_vec();
            fields.extend(self.right.iter().cloned());
            join.detail(format!("Output: {}", fields.join(", ")));
            left.detail(format!("Output: {}", self.left.join(", ")));
            hash.detail(format!("Output: {output}"));
            right.detail(format!("Output: {output}"));
        }
        join.detail(format!("Hash Cond: {}", self.equality));
        if !self.residual.is_empty() {
            join.detail(format!("Join Filter: {}", and(&self.residual)));
        }
        hash.child(right);
        join.child(left);
        join.child(hash);
        let attach = |owner: &mut Tree, inputs: &[Probe], terms: &[Aggregate], kind: &str| {
            for term in terms {
                if !term.plan.matches_probe(inputs.get(term.index)?) {
                    return None;
                }
                owner.subplan(
                    &format!("{kind} expr_{}", term.number),
                    &term.plan.render(verbose),
                );
            }
            Some(())
        };
        attach(&mut join, probes, &self.on, "SubPlan")?;
        root.child(join);
        attach(&mut root, probes, &self.guards, "SubPlan")?;
        for (i, item) in self.assignments.iter().enumerate() {
            let probe = probes.get(item.index)?;
            if !matches!(probe.kind, ProbeKind::Scalar) {
                return None;
            }
            let mut node = &probe.input;
            while let Some(next) = node.unary_input() {
                node = next;
            }
            let nested = match node {
                Node::ScalarApply { probes, .. } => probes.as_slice(),
                Node::OneRow => &[],
                _ => return None,
            };
            if nested.len() != item.nested.len() {
                return None;
            }
            let mut result = Tree::node("Result");
            if verbose {
                result.detail(format!("Output: {}", item.output.join(", ")));
            }
            attach(&mut result, nested, &item.nested, "InitPlan")?;
            root.subplan(&format!("SubPlan multiexpr_{}", i + 1), &result);
        }
        Some(root)
    }
}
