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

//! Decorrelate EXISTS across a product using an ordered pair of equalities.
//! Each candidate pair must contribute once, regardless of the number of
//! witnesses. Neither input to the product can lose duplicate rows.
use physical_plan::OperatorKind;
use super::*;
use physical_plan::{HeapFetch, ScalarProbe};
use query::{Comparison, Predicate, Var};

pub(in super::super) struct Choice {
    candidates: [u64; 2],
    witnesses: [u64; 2],
    fields: [usize; 2],
    layout: [ColumnDesc; 2],
    upper: i64,
    unique: bool,
}

pub(super) fn equality(p: &Predicate) -> Option<(&Var, &Var)> {
    let Predicate::Compare {
        left,
        right,
        operator,
        ..
    } = p
    else {
        return None;
    };
    let (
        Expr::OuterColumn {
            levels: 1,
            value: ColumnRef::Column(a),
        },
        Expr::Column(ColumnRef::Column(b)),
    ) = (match (left, right) {
        (Expr::OuterColumn { .. }, _) => (left, right),
        _ => (right, left),
    })
    else {
        return None;
    };
    (access::key_comparison(*operator) == Some(Comparison::Eq)
        && b.relation.0 == 0
        && a.column_type.sql_type == b.column_type.sql_type
        && a.column_type.sql_type.is_signed_integer())
    .then_some((a, b))
}

fn inspect<C: PlanCatalog>(
    catalog: &C,
    source: &query::RelationRef<'_>,
    predicates: &[Predicate],
    test: &Predicate,
    spec: &ProjectionSpec<'_>,
) -> Option<Choice> {
    let [a, b] = predicates else { return None };
    let mut pairs = [equality(a)?, equality(b)?];
    pairs.sort_by_key(|(v, _)| v.relation.0);
    let [(x, u), (y, v)] = pairs;
    if x.relation.0 != 0 || y.relation.0 != 1 || u.identity == v.identity {
        return None;
    }
    let Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(key)),
        operator,
        right: Expr::SignedInteger { value, .. },
        ..
    } = test
    else {
        return None;
    };
    if key.relation != x.relation
        || key.identity != x.identity
        || access::key_comparison(*operator) != Some(Comparison::Lt)
    {
        return None;
    }
    let candidates = [x.catalog_id()?.0, y.catalog_id()?.0];
    let witnesses = [u.catalog_id()?.0, v.catalog_id()?.0];
    if !spec.projection.iter().all(|p| {
        matches!(&p.expression,Expr::Column(ColumnRef::Column(v))
        if v.catalog_id().is_some_and(|id|candidates.get(v.relation.0)==Some(&id.0)))
    }) {
        return None;
    }
    Some(Choice {
        candidates,
        witnesses,
        fields: [
            catalog.scan_slot(source, witnesses[0])?,
            catalog.scan_slot(source, witnesses[1])?,
        ],
        layout: [x.column_type.clone(), y.column_type.clone()],
        upper: *value,
        unique: false,
    })
}

pub(in super::super) fn choose<C: PlanCatalog>(
    catalog: &C,
    outer: &LogicalPlan<'_>,
    filters: &[Predicate],
    probes: &[(usize, crate::ScalarProbe<'_>)],
    spec: &ProjectionSpec<'_>,
) -> Result<Option<Choice>, C::Error> {
    let LogicalPlan::Join {
        left,
        right,
        kind: query::JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
    } = outer
    else {
        return Ok(None);
    };
    let [(id, crate::ScalarProbe::Rows(p))] = probes else {
        return Ok(None);
    };
    let (
        LogicalPlan::Scan {
            table: l,
            lock: None,
            ..
        },
        LogicalPlan::Scan {
            table: r,
            lock: None,
            ..
        },
        LogicalPlan::Scan {
            table: source,
            lock: None,
            ..
        },
    ) = (&**left, &**right, &p.input)
    else {
        return Ok(None);
    };
    if !conditions.is_empty()
        || !on_probes.is_empty()
        || [l, r, source]
            .iter()
            .any(|t| t.index_hints.is_some() || t.sampling.is_some())
        || !catalog.join_methods().nested_loop
        || !catalog.index_scans_enabled()
        || !spec.filter.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || !spec.order.is_empty()
        || spec.distinct
        || spec.lock.is_some()
        || p.independent
        || p.kind != query::SubqueryKind::Set
        || !p.children.is_empty()
        || !p.order.is_empty()
        || p.limit.count.is_some()
        || p.limit.offset != 0
        || !p.target.expression.is_immutable()
    {
        return Ok(None);
    }
    let [a, b] = filters else { return Ok(None) };
    let exists = |e: &Predicate| matches!(e,Predicate::Exists{negated:false,query:Expr::Subquery{index,..}} if index==id);
    let test = if exists(a) {
        b
    } else if exists(b) {
        a
    } else {
        return Ok(None);
    };
    let Some(mut path) = inspect(catalog, source, &p.predicates, test, spec) else {
        return Ok(None);
    };
    path.unique = catalog.strict_join_columns(source, &path.witnesses)?;
    Ok((path.unique || catalog.join_methods().merge).then_some(path))
}

fn covered<T, I>(table: T, index: I, search: IndexSearch) -> Node<T, I> {
    Node::draft(OperatorKind::Scan {
        table,
        access: ScanAccess::Secondary { index, key: search },
    })
}

fn point(slot: usize) -> IndexSearch {
    IndexSearch::Outer {
        slot: InputSlot(slot),
        position: 0,
        covered: true,
    }
}

fn scan<T, I>(root: &mut Node<T, I>) -> Option<&mut Node<T, I>> {
    match root {
        Node { kind: OperatorKind::Projection { input, .. }, .. } | Node { kind: OperatorKind::Filter { input, .. }, .. } | Node { kind: OperatorKind::BindOuter { input }, .. } => {
            scan(input)
        }
        n if super::super::shape::full_scan(n).is_some() => Some(n),
        _ => None,
    }
}

impl Choice {
    pub(in super::super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        slots: &[Vec<u64>],
        probes: &mut [ScalarProbe<C::Table, C::Index>],
    ) -> Result<Option<[u64; 2]>, C::Error> {
        let [probe] = probes else { return Ok(None) };
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Table(r),
            ..
        }, .. } = root
        else {
            return Ok(None);
        };
        let (Some(first), Some(pair)) = (scan(outer), scan(&mut probe.input)) else {
            return Ok(None);
        };
        let (Node { kind: OperatorKind::Scan { table: l, .. }, .. }, Node { kind: OperatorKind::Scan { table: w, .. }, .. }) = (&*first, &*pair) else {
            return Ok(None);
        };
        let [x, y] = self.candidates;
        let Some(left) = catalog
            .strict_point_index(l, x)?
            .filter(|p| !p.fetch_heap && p.positions == [0])
        else {
            return Ok(None);
        };
        let Some(right) = catalog
            .strict_point_index(r, y)?
            .filter(|p| !p.fetch_heap && p.positions == [0])
        else {
            return Ok(None);
        };
        let Some(pair_index) = catalog
            .covering_index(w, &self.witnesses, &self.witnesses)?
            .filter(|p| !p.fetch_heap && p.positions == [0, 1])
        else {
            return Ok(None);
        };
        let a = slots[0].iter().position(|v| *v == x).ok_or(Unsupported)?;
        let b = slots[1].iter().position(|v| *v == y).ok_or(Unsupported)?;
        let Node { kind: OperatorKind::Scan { table: l, .. }, .. } = std::mem::replace(first, Node::draft(OperatorKind::OneRow)) else {
            unreachable!()
        };
        let Node { kind: OperatorKind::Scan { table: w, .. }, .. } = std::mem::replace(pair, Node::draft(OperatorKind::OneRow)) else {
            unreachable!()
        };
        let Node { kind: OperatorKind::Join {
            inner: Inner::Table(r),
            ..
        }, .. } = std::mem::replace(root, Node::draft(OperatorKind::OneRow))
        else {
            unreachable!()
        };
        let range = IndexSearch::Tuple(TupleSearch {
            heap: Some(HeapFetch::Member {
                position: 0,
                covered: true,
            }),
            bitmap: false,
            comparison: sql_types::postgres::Comparison::Lt,
            bound: vec![values::ScalarValue::bigint(self.upper)],
        });
        let driver = project(covered(l, left.storage, range), [a]);
        let [lcol, rcol] = self.layout.clone();
        let candidates = if self.unique {
            let rows = project(covered(w, pair_index.storage, point(0)), self.fields);
            let join = Node::draft(OperatorKind::Join {
                outer: Box::new(driver),
                inner: query(rows, self.layout.to_vec()),
                method: JoinMethod::NestedLoop { probe: None },
                condition: condition(InnerReuse::Scan, true),
            });
            project(join, [0, 2])
        } else {
            let rows = project(index(w, pair_index.storage), self.fields);
            let distinct = Node::draft(OperatorKind::Distinct {
                input: Box::new(rows),
                keys: vec![key(InputSlot(0)), key(InputSlot(1))],
                input_layout: Arc::new(RowLayout::new(self.layout.to_vec())),
            });
            let join = Node::draft(OperatorKind::Join {
                outer: Box::new(distinct),
                inner: query(driver, vec![lcol]),
                method: JoinMethod::Merge {
                    keys: vec![(InputSlot(0), InputSlot(0))],
                },
                condition: condition(InnerReuse::Scan, false),
            });
            project(join, [2, 1])
        };
        let matches = project(covered(r, right.storage, point(1)), [b]);
        let join = Node::draft(OperatorKind::Join {
            outer: Box::new(candidates),
            inner: query(matches, vec![rcol]),
            method: JoinMethod::NestedLoop { probe: None },
            condition: condition(InnerReuse::Scan, true),
        });
        *root = project(join, [0, 2]);
        Ok(Some(self.candidates))
    }
}
