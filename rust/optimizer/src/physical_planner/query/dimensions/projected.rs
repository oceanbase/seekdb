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

//! Pull a restricted product through a null-rejecting equality. The
//! projected tuple (including any constant fields) must be reconstructed
//! before the next LATERAL input can observe it.
use physical_plan::OperatorKind;
use super::*;
use query::ColumnIdentity;

pub(in super::super) struct Path {
    probe: u64,
    build: u64,
    filter: Predicate,
    propagated: Predicate,
    recheck: Predicate,
}

pub(super) fn split<'a, 's>(
    node: &'a LogicalPlan<'s>,
    expected: JoinKind,
) -> Option<(&'a LogicalPlan<'s>, &'a LogicalPlan<'s>, &'a [Predicate])> {
    let LogicalPlan::Join {
        left,
        right,
        kind,
        conditions,
        on_probes,
        lock: None,
    } = node
    else {
        return None;
    };
    (*kind == expected && on_probes.is_empty()).then_some((left, right, conditions))
}

fn key(p: &Predicate, base: usize) -> Option<(u64, usize)> {
    let Predicate::Compare {
        operator,
        left: Expr::Column(ColumnRef::Column(a)),
        right: Expr::Column(ColumnRef::Column(b)),
        ..
    } = p
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(Comparison::Eq)
        || !a.column_type.sql_type.is_signed_integer()
        || !b.column_type.sql_type.is_signed_integer()
    {
        return None;
    }
    let (a, b) = if a.relation.0 == base { (a, b) } else { (b, a) };
    let ColumnIdentity::Output(i) = b.identity else {
        return None;
    };
    (a.relation.0 == base && b.relation.0 == 2).then_some((a.catalog_id()?.0, i.0))
}

impl Path {
    pub(in super::super) fn choose(node: &LogicalPlan<'_>, filters: &[Predicate]) -> Option<Self> {
        let [p] = filters else { return None };
        let Predicate::Compare {
            operator,
            left,
            right,
            ..
        } = p
        else {
            return None;
        };
        if access::key_comparison(*operator) != Some(Comparison::Eq) {
            return None;
        }
        let (var, literal) = match (left, right) {
            (Expr::Column(ColumnRef::Column(v)), k @ Expr::SignedInteger { .. })
            | (k @ Expr::SignedInteger { .. }, Expr::Column(ColumnRef::Column(v))) => (v, k),
            _ => return None,
        };
        let ColumnIdentity::Output(i) = var.identity else {
            return None;
        };
        if var.relation.0 != 2 || !var.column_type.sql_type.is_signed_integer() {
            return None;
        }
        let (base, last, []) = split(node, JoinKind::Inner)? else {
            return None;
        };
        if !matches!(last, LogicalPlan::Inline { lateral: true, .. }) {
            return None;
        }
        let (a, joined, [link]) = split(base, JoinKind::Left)? else {
            return None;
        };
        let (b, derived, [equated]) = split(joined, JoinKind::Inner)? else {
            return None;
        };
        let LogicalPlan::Inline {
            input,
            lateral: false,
            row_presence: false,
            ..
        } = derived
        else {
            return None;
        };
        let LogicalPlan::Project {
            input,
            columns,
            final_outputs,
            ..
        } = input.as_ref()
        else {
            return None;
        };
        let (c, d, []) = split(input, JoinKind::Inner)? else {
            return None;
        };
        if !shape::scan_at(a, 0)
            || !shape::scan_at(b, 1)
            || !shape::scan_at(c, 0)
            || !shape::scan_at(d, 1)
            || !final_outputs.is_empty()
            || !columns.iter().all(|t| {
                matches!(
                    t.expression,
                    Expr::SignedInteger { .. } | Expr::Column(ColumnRef::Column(_))
                )
            })
        {
            return None;
        }
        let (probe, build) = key(link, 0)?;
        let (_, matched) = key(equated, 1)?;
        let Expr::Column(ColumnRef::Column(x)) = &columns.get(build)?.expression else {
            return None;
        };
        let Expr::Column(ColumnRef::Column(y)) = &columns.get(matched)?.expression else {
            return None;
        };
        if x.relation.0 != 0
            || y.relation.0 != 1
            || matched != i.0
            || x.catalog_id().is_none()
            || y.catalog_id().is_none()
        {
            return None;
        }
        let mut filter = p.clone();
        filter.substitute_columns(&mut |_, _| {
            let mut local = y.clone();
            local.relation = RelationIndex(0);
            Some(Expr::Column(ColumnRef::Column(local)))
        });
        let mut propagated = equated.clone();
        propagated.substitute_columns(&mut |mut v, _| {
            if v.relation.0 == 2 {
                return Some(literal.clone());
            }
            v.relation = RelationIndex(0);
            Some(Expr::Column(ColumnRef::Column(v)))
        });
        // Retain a residual check in the physical input order so the
        // executor can abandon its hash table under memory pressure.
        let mut recheck = link.clone();
        recheck.substitute_columns(&mut |mut v, _| {
            if v.relation.0 == 0 {
                v.relation = RelationIndex(2);
            } else {
                v = x.clone();
                v.relation = RelationIndex(3);
            }
            Some(Expr::Column(ColumnRef::Column(v)))
        });
        Some(Self {
            recheck,
            probe,
            build: x.catalog_id()?.0,
            filter,
            propagated,
        })
    }

    pub(in super::super) fn build<C: PlanCatalog>(
        self,
        node: LogicalPlan<'_>,
        catalog: &mut C,
        parameters: &mut BTreeMap<usize, SqlType>,
    ) -> Result<(Node<C::Table, C::Index>, Vec<Vec<u64>>, Vec<ColumnOrigin>), C::Error> {
        let LogicalPlan::Join {
            left, right: last, ..
        } = node
        else {
            return Err(Unsupported.into());
        };
        let LogicalPlan::Join { left: a, right, .. } = *left else {
            return Err(Unsupported.into());
        };
        let LogicalPlan::Join { left: b, right, .. } = *right else {
            return Err(Unsupported.into());
        };
        let LogicalPlan::Inline {
            input: sub,
            schema,
            alias,
            name,
            ..
        } = *right
        else {
            return Err(Unsupported.into());
        };
        let LogicalPlan::Project {
            input: branch,
            columns,
            ..
        } = *sub
        else {
            return Err(Unsupported.into());
        };
        let LogicalPlan::Join {
            left: c, right: d, ..
        } = *branch
        else {
            return Err(Unsupported.into());
        };
        let a = input(*a, &[], &[], &[], catalog, parameters)?;
        let b = input(*b, &[], &[], &[], catalog, parameters)?;
        let c = input(*c, &[], &[], &[], catalog, parameters)?;
        let d = input(*d, &[], &[], &[], catalog, parameters)?;
        let mut layout = Vec::new();
        d.append_columns(&mut layout)?;
        let restricted = |source, slots: &[u64], test: &Predicate| -> Result<_, C::Error> {
            let predicate = PhysicalExprBuilder::join(vec![slots]).predicate(test)?;
            Ok(Node::draft(OperatorKind::Filter {
                input: Box::new(outer_node(source)),
                predicates: physical_expr::ExpressionGroup::predicates(vec![predicate]),
            }))
        };
        let left = restricted(b.source, &b.slots, &self.propagated)?;
        let right = restricted(d.source, &d.slots, &self.filter)?;
        let pair = product(left, plan(right, layout), vec![]);
        let probe = product(pair, a.source, vec![]);
        let field = |slots: &[u64], id| slots.iter().position(|&v| v == id).ok_or(Unsupported);
        let start_a = b.slots.len() + d.slots.len();
        let start_c = start_a + a.slots.len();
        let root = Node::draft(OperatorKind::Join {
            outer: Box::new(probe),
            inner: c.source,
            condition: condition(vec![PhysicalExprBuilder::join(vec![
                &b.slots, &d.slots, &a.slots, &c.slots,
            ])
            .predicate(&self.recheck)?]),
            method: JoinMethod::Hash {
                outer: vec![InputSlot(start_a + field(&a.slots, self.probe)?)],
                inner: InputSlot(field(&c.slots, self.build)?),
            },
        });
        let forward = |i| ProjectionItem::Forward(InputSlot(i));
        let mut items = (start_a..start_c)
            .chain(0..b.slots.len())
            .map(forward)
            .collect::<Vec<_>>();
        for t in &columns {
            items.push(match &t.expression {
                Expr::SignedInteger { value, .. } => {
                    ProjectionItem::Constant(
                        values::ScalarValue::bigint(*value),
                        crate::physical_planner::builder::output_column(&t.expression)?,
                    )
                }
                Expr::Column(ColumnRef::Column(v)) => {
                    let id = v.catalog_id().ok_or(Unsupported)?.0;
                    forward(if v.relation.0 == 0 {
                        start_c + field(&c.slots, id)?
                    } else {
                        b.slots.len() + field(&d.slots, id)?
                    })
                }
                _ => return Err(Unsupported.into()),
            })
        }
        let prefix = Node::draft(OperatorKind::Projection {
            input: Box::new(root),
            expressions: Projection::from_items(items, 0),
        });
        let mut slots = vec![a.slots, b.slots, (1..=columns.len() as u64).collect()];
        let last = input(*last, &[], &slots, &[], catalog, parameters)?;
        slots.push(last.slots);
        let mut bind = condition(vec![]);
        bind.lateral = true;
        let joined = Node::draft(OperatorKind::Join {
            outer: Box::new(prefix),
            inner: last.source,
            condition: bind,
            method: JoinMethod::NestedLoop { probe: None },
        });
        let origin = ColumnOrigin {
            alias,
            schema,
            table: name,
            ..Default::default()
        };
        Ok((joined, slots, vec![a.origin, b.origin, origin, last.origin]))
    }
}
