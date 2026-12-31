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

//! Extract necessary per-input restrictions from a disjunctive join.
//! The full join condition is still checked on every candidate pair.
use physical_plan::OperatorKind;
use super::{
    access, input, ColumnOrigin, LogicalPlan, PhysicalExprBuilder, PlanCatalog, ProjectionSpec, Unsupported,
};
use physical_plan::{
    HeapFetch, Inner, InnerReuse, JoinCondition, JoinMethod, JoinOutput, Operator as Node,
    PhysicalPlan, PrimaryKeySelection, PrimaryScan, Projection, ProjectionItem, ScanAccess,
    TupleSearch,
};
use query::{
    ColumnRef, Comparison, Expr, JoinKind, LogicalOperator as Op, Predicate, RelationIndex,
};
use physical_expr::InputSlot;
use values::ScalarValue;
use sql_types::{RowLayout, SqlType};
use std::collections::BTreeMap;

struct Term {
    column: u64,
    comparison: Comparison,
    value: i64,
    expr: Expr,
}

fn extract(p: &Predicate, side: usize) -> Option<Vec<Term>> {
    match p {
        Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(v)),
            right: Expr::SignedInteger { value, .. },
            operator,
            ..
        } if v.relation.0 < 2 && v.column_type.sql_type.oid() == sql_types::Oid::INT4 => {
            let comparison = access::key_comparison(*operator)?;
            if !matches!(
                comparison,
                Comparison::Eq | Comparison::Lt | Comparison::Le | Comparison::Gt | Comparison::Ge
            ) {
                return None;
            }
            Some(if v.relation.0 == side {
                vec![Term {
                    column: v.catalog_id()?.0,
                    comparison,
                    value: *value,
                    expr: Expr::Predicate(Box::new(p.clone())),
                }]
            } else {
                vec![]
            })
        }
        Predicate::Logical { operator, operands } if matches!(operator, Op::Or | Op::And) => {
            let mut result = vec![];
            let mut unrestricted = false;
            for operand in operands {
                let Expr::Predicate(child) = operand else {
                    return None;
                };
                let terms = extract(child, side)?;
                if *operator == Op::Or && terms.is_empty() {
                    unrestricted = true
                }
                if *operator == Op::And && !result.is_empty() && !terms.is_empty() {
                    // Two local conjuncts cannot be flattened into a single OR.
                    return None;
                }
                result.extend(terms);
            }
            Some(if unrestricted { vec![] } else { result })
        }
        _ => None,
    }
}

pub(super) struct Path {
    condition: Predicate,
    restrictions: [Vec<Term>; 2],
    reverse: bool,
}

impl Path {
    pub(super) fn choose<C: PlanCatalog>(
        catalog: &C,
        node: &LogicalPlan<'_>,
        spec: &ProjectionSpec<'_>,
    ) -> Result<Option<Self>, C::Error> {
        let LogicalPlan::Join {
            left,
            right,
            kind: JoinKind::Inner,
            conditions,
            on_probes,
            lock: None,
        } = node
        else {
            return Ok(None);
        };
        if !on_probes.is_empty() || !catalog.join_methods().nested_loop || spec.lock.is_some() {
            return Ok(None);
        }
        let p = match (conditions.as_slice(), spec.filter.as_slice()) {
            ([p], []) | ([], [p]) => p,
            _ => return Ok(None),
        };
        if !matches!(
            p,
            Predicate::Logical {
                operator: Op::Or,
                ..
            }
        ) || !p.is_immutable()
        {
            return Ok(None);
        }
        let (Some(a), Some(b)) = (extract(p, 0), extract(p, 1)) else {
            return Ok(None);
        };
        if a.len() < 2 && b.len() < 2 {
            return Ok(None);
        }
        let mut costs = [0.0; 2];
        for (i, (child, terms)) in [(left, &a), (right, &b)].into_iter().enumerate() {
            let Some((_, table)) = super::shape::logical_scan(child) else {
                return Ok(None);
            };
            let rows = catalog.estimated_rows(table)?.unwrap_or(1000.0);
            let mut fraction = if terms.is_empty() { 1.0 } else { 0.0f32 };
            for term in terms {
                fraction += if term.comparison == Comparison::Eq {
                    1.0 / catalog
                        .estimated_groups(table, term.column)?
                        .unwrap_or(200.0)
                        .max(1.0)
                } else {
                    1.0 / 3.0
                };
            }
            costs[i] = rows * fraction.min(1.0);
        }
        Ok(Some(Self {
            condition: p.clone(),
            restrictions: [a, b],
            reverse: costs[0] <= costs[1],
        }))
    }

    pub(super) fn build<C: PlanCatalog>(
        self,
        node: LogicalPlan<'_>,
        spec: &mut ProjectionSpec<'_>,
        catalog: &mut C,
        parameters: &mut BTreeMap<usize, SqlType>,
    ) -> Result<(Node<C::Table, C::Index>, Vec<Vec<u64>>, Vec<ColumnOrigin>), C::Error> {
        let LogicalPlan::Join { left, right, .. } = node else {
            return Err(Unsupported.into());
        };
        let mut slots = Vec::new();
        let mut origins = Vec::new();
        let mut inputs = Vec::new();
        for (leaf, terms) in [*left, *right].into_iter().zip(self.restrictions) {
            let scan = input(leaf, &[], &[], &[], catalog, parameters)?;
            let mut columns = Vec::new();
            scan.append_columns(&mut columns)?;
            let Inner::Table(table) = scan.source else {
                return Err(Unsupported.into());
            };
            let path = bitmap(catalog, &table, &terms)?.unwrap_or(ScanAccess::Table(
                PrimaryScan::Serial(PrimaryKeySelection::Full),
            ));
            let mut root = Node::draft(OperatorKind::Scan {
                table,
                access: path,
            });
            if !terms.is_empty() {
                let mut local = Predicate::Logical {
                    operator: Op::Or,
                    operands: terms.into_iter().map(|t| t.expr).collect(),
                };
                local.substitute_columns(&mut |mut v, _| {
                    v.relation = RelationIndex(0);
                    Some(Expr::Column(ColumnRef::Column(v)))
                });
                let pred = PhysicalExprBuilder::new(&scan.slots).predicate(&local)?;
                root = Node::draft(OperatorKind::Filter {
                    input: Box::new(root),
                    predicates: physical_expr::ExpressionGroup::predicates(vec![pred]),
                });
            }
            inputs.push(PhysicalPlan {
                root,
                output: RowLayout::new(columns),
            });
            slots.push(scan.slots);
            origins.push(scan.origin);
        }
        let mut p = self.condition;
        if self.reverse {
            inputs.reverse();
            p.substitute_columns(&mut |mut v, _| {
                v.relation = RelationIndex(1 - v.relation.0);
                Some(Expr::Column(ColumnRef::Column(v)))
            });
        }
        let i = usize::from(self.reverse);
        let test = PhysicalExprBuilder::join(vec![&slots[i], &slots[1 - i]]).predicate(&p)?;
        let inner = inputs.pop().ok_or(Unsupported)?;
        let outer = inputs.pop().ok_or(Unsupported)?;
        let mut root = Node::draft(OperatorKind::Join {
            outer: Box::new(outer.root),
            inner: Inner::Query(Box::new(inner)),
            method: JoinMethod::NestedLoop { probe: None },
            condition: JoinCondition {
                reuse: InnerReuse::Materialize,
                on_probes: vec![],
                predicates: physical_expr::ExpressionGroup::predicates(vec![test]),
                output: JoinOutput::Matches,
                left_nulls: None,
                lateral: false,
                parent_width: 0,
            },
        });
        if self.reverse {
            let n = slots[1].len();
            let items = (n..n + slots[0].len())
                .chain(0..n)
                .map(|i| ProjectionItem::Forward(InputSlot(i)))
                .collect();
            root = Node::draft(OperatorKind::Projection {
                input: Box::new(root),
                expressions: Projection::from_items(items, 0),
            });
        }
        spec.filter.clear();
        Ok((root, slots, origins))
    }
}

/// Expand a scan disjunction into independent index probes. Bitmap union
/// deduplicates overlapping row IDs. Keep the original OR for recheck.
pub(super) fn scan<C: PlanCatalog>(
    catalog: &C,
    source: &query::RelationRef<'_>,
    table: &C::Table,
    filters: &[Predicate],
) -> Result<Option<super::AccessStrategy<C::Index>>, C::Error> {
    let [test @ Predicate::Logical {
        operator: Op::Or,
        operands,
    }] = filters
    else {
        return Ok(None);
    };
    if !(2..=16).contains(&operands.len()) || !test.is_immutable()
        || !operands.iter().all(|e| matches!(e, Expr::Predicate(p)
            if matches!(**p, Predicate::Compare { comparison_type: query::ComparisonType::Value, .. }))) {
        return Ok(None);
    }
    let Some(terms) = extract(test, 0) else {
        return Ok(None);
    };
    if terms.len() != operands.len()
        || terms.iter().all(|t| t.column == terms[0].column)
        || terms
            .iter()
            .any(|t| t.comparison != Comparison::Eq || i32::try_from(t.value).is_err())
    {
        return Ok(None);
    }
    let Some(rows) = catalog.analyzed_rows(source)? else {
        return Ok(None);
    };
    if !crate::physical_planner::cost::prefer_bitmap_points(
        rows,
        catalog.estimated_payload(source)?,
        terms.len(),
        catalog.random_page_cost(),
    ) {
        return Ok(None);
    }
    for term in &terms {
        if !catalog.strict_join_key(source, term.column)? {
            return Ok(None);
        }
    }
    Ok(match bitmap(catalog, table, &terms)? {
        Some(ScanAccess::BitmapOr(paths)) => Some(super::AccessStrategy::BitmapOr(paths)),
        _ => None,
    })
}

fn bitmap<C: PlanCatalog>(
    catalog: &C,
    table: &C::Table,
    terms: &[Term],
) -> Result<Option<ScanAccess<C::Index>>, C::Error> {
    let mut groups: Vec<(u64, TupleSearch)> = Vec::new();
    for t in terms {
        let point = t.comparison == Comparison::Eq;
        let value = ScalarValue::bigint(t.value);
        if point {
            if let Some((_, key)) = groups
                .iter_mut()
                .find(|(c, k)| *c == t.column && k.comparison == Comparison::Eq)
            {
                key.bound.push(value);
                continue;
            }
        }
        groups.push((
            t.column,
            TupleSearch {
                heap: point.then_some(HeapFetch::BitmapPoints),
                comparison: t.comparison,
                bound: vec![value],
                bitmap: true,
            },
        ));
    }
    if groups.len() < 2 {
        return Ok(None);
    }
    let mut paths = Vec::new();
    for (column, key) in groups {
        let Some(index) = catalog.bitmap_key(table, column, key.comparison != Comparison::Eq)?
        else {
            return Ok(None);
        };
        paths.push((index, key));
    }
    Ok(Some(ScanAccess::BitmapOr(paths)))
}

/// A pure row count needs no payload from a matching index tuple.
pub(super) fn count_alternatives(spec: &ProjectionSpec<'_>, node: &LogicalPlan<'_>) -> bool {
    let LogicalPlan::Join {
        conditions,
        lock: None,
        ..
    } = node
    else {
        return false;
    };
    matches!(
        (conditions.as_slice(), spec.filter.as_slice()),
        (
            [Predicate::Logical {
                operator: Op::Or,
                ..
            }],
            []
        ) | (
            [],
            [Predicate::Logical {
                operator: Op::Or,
                ..
            }]
        )
    ) && spec.order.is_empty()
        && spec.group_keys.is_empty()
        && spec.group_sets.is_empty()
        && spec.having.is_empty()
        && spec.lock.is_none()
        && matches!(spec.projection.as_slice(),[item] if matches!(&item.expression,Expr::Aggregate(a)
            if a.function.as_ref().is_some_and(|p| p.oid == sql_types::postgres::builtins::procedure::COUNT_STAR)
            && a.filter.is_none() && a.order.is_empty() && a.arguments.is_empty() && a.ordered_alias.is_none()))
}

pub(super) fn alternatives<C: PlanCatalog>(
    catalog: &C,
    inner: &mut super::Input<C::Table, C::Index>,
    slots: &[u64],
    kind: JoinKind,
    on: &mut Vec<Predicate>,
    filters: &mut Vec<Predicate>,
) -> Result<bool, C::Error> {
    let Inner::Table(table) = &inner.source else {
        return Ok(false);
    };
    let predicate = match (kind, on.as_slice(), filters.as_slice()) {
        (JoinKind::Inner, [], [p]) | (JoinKind::Inner | JoinKind::Left, [p], []) => p,
        _ => return Ok(false),
    };
    let Some((vars, key)) = access::join_keys(predicate, RelationIndex(1)) else {
        return Ok(false);
    };
    let Some(inputs) = vars
        .iter()
        .map(|v| {
            if v.relation.0 != 0 || !v.column_type.sql_type.is_signed_integer() {
                return None;
            }
            let id = v.catalog_id()?.0;
            slots.iter().position(|&k| k == id).map(InputSlot)
        })
        .collect::<Option<Vec<_>>>()
        .filter(|v| v.len() > 1)
    else {
        return Ok(false);
    };
    let Some(path) = catalog
        .strict_point_index(table, key)?
        .filter(|p| !p.fetch_heap && p.positions == [0])
    else {
        return Ok(false);
    };
    let search = physical_plan::IndexSearch::OuterAny(inputs);
    if !super::coalesced::indexed::<C>(inner, path.storage, search)? {
        return Ok(false);
    }
    // All disjuncts are strict equalities on the same leading key.
    // An unmatched preserved row is emitted by the loop after the last range.
    on.clear();
    filters.clear();
    Ok(true)
}
