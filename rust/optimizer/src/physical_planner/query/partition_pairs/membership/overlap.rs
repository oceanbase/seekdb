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

//! For EXISTS, only the candidate side can require unmatched rows. A
//! multi-column join can use any subset of its equalities for routing,
//! but hashes and checks the whole key.
use physical_plan::OperatorKind;
use super::*;
use sql_types::Oid;

fn equality(p: &Predicate) -> Option<[u64; 2]> {
    let Predicate::Compare {
        left,
        right,
        operator,
        ..
    } = p
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(query::Comparison::Eq) {
        return None;
    }
    let (a, b) = (left.sql_type()?, right.sql_type()?);
    if !(a.is_signed_integer() && a == b)
        && ![a, b].iter().all(|ty| {
            matches!(ty.oid(), Oid::TEXT | Oid::VARCHAR)
                && ty.text_collation() == Some(charset::TextCollation::C)
        })
    {
        return None;
    }
    let (x, y) = if left.references_outer() {
        (left, right)
    } else {
        (right, left)
    };
    let Expr::OuterColumn {
        levels: 1,
        value: ColumnRef::Column(l),
    } = x
    else {
        return None;
    };
    let Expr::Column(ColumnRef::Column(r)) = y else {
        return None;
    };
    Some([l.catalog_id()?.0, r.catalog_id()?.0])
}

pub(super) fn build<C: PlanCatalog>(
    catalog: &C,
    tables: [&C::Table; 2],
    slots: &[u64],
    inner: &Input<C::Table, C::Index>,
    conditions: &[Predicate],
    anti: bool,
    filters: &[Predicate],
) -> Result<Option<Node<C::Table, C::Index>>, C::Error> {
    if conditions.is_empty() {
        return Ok(None);
    }
    let Some(routes) = conditions.iter().map(equality).collect::<Option<Vec<_>>>() else {
        return Ok(None);
    };
    let groups = catalog.join_subtrees(
        tables,
        &routes,
        [filters, &[]],
        Some(query::PartitionJoinBounds {
            preserve: [anti, false],
            interval: None,
        }),
    )?;
    if groups.is_empty() {
        return Ok(None);
    }
    let Some(keys) = routes
        .iter()
        .map(|[l, r]| {
            Some((
                InputSlot(slots.iter().position(|x| x == l)?),
                InputSlot(inner.slots.iter().position(|x| x == r)?),
            ))
        })
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    let mut columns = vec![];
    inner.append_columns(&mut columns)?;
    let output = RowLayout::new(columns);
    let mut bindings = PhysicalExprBuilder::join(vec![slots]);
    let predicates = filters
        .iter()
        .map(|p| bindings.predicate(p))
        .collect::<Result<Vec<_>, _>>()?;
    let branch = |leaves: Vec<(C::Table, f32)>, conditions: &[Arc<PhysicalExpr>]| {
        let mut children = leaves
            .into_iter()
            .map(|(t, _)| filtered(t, conditions))
            .collect::<Vec<_>>();
        if children.len() == 1 {
            children.pop().unwrap()
        } else {
            Node::draft(OperatorKind::Append { children })
        }
    };
    let mut children: Vec<_> = groups
        .into_iter()
        .map(|[a, b]| Node::draft(OperatorKind::Join {
            outer: Box::new(branch(a, &predicates)),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root: branch(b, &[]),
                output: output.clone(),
            })),
            method: JoinMethod::HashPairs {
                build_left: true,
                keys: keys.clone(),
                widths: (slots.len(), inner.slots.len()),
            },
            condition: JoinCondition {
                output: if anti {
                    JoinOutput::Anti
                } else {
                    JoinOutput::Semi
                },
                left_nulls: None,
                on_probes: vec![],
                reuse: InnerReuse::Scan,
                lateral: false,
                parent_width: 0,
                predicates: Default::default(),
            },
        }))
        .collect();
    Ok(if children.len() == 1 {
        children.pop()
    } else {
        Some(Node::draft(OperatorKind::Append { children }))
    })
}
