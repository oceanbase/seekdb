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

//! Choose an index path for equality against a single projected row.
//! When the scan must preserve unmatched keys it needs the entire index.
//! Otherwise the constant key supplies an exact index bound.
use physical_plan::OperatorKind;
use super::{access, LogicalPlan, PlanCatalog, ProjectionSpec};
use physical_plan::{
    HeapFetch, IndexSearch, Inner, InnerReuse, JoinMethod, JoinOutput, Operator as Node,
    PhysicalPlan, Projection, ProjectionItem as Item, ScanAccess, TupleSearch,
};
use query::{ColumnIdentity, ColumnRef, Comparison, Expr, JoinKind, Predicate};
use physical_expr::InputSlot;
use values::ScalarValue;

#[derive(Clone, Copy)]
pub(super) struct Request {
    key: u64,
    field: usize,
    kind: JoinKind,
}

pub(super) fn request(spec: &ProjectionSpec<'_>, node: &LogicalPlan<'_>) -> Option<Request> {
    let LogicalPlan::Join {
        kind,
        left,
        right,
        conditions,
        on_probes,
        lock: None,
    } = node
    else {
        return None;
    };
    super::shape::logical_scan(left)?;
    let LogicalPlan::Inline {
        input,
        lateral: false,
        row_presence: false,
        ..
    } = &**right
    else {
        return None;
    };
    if !matches!(input.as_ref(),LogicalPlan::Project {input,..} if matches!(**input, LogicalPlan::OneRow))
        || !on_probes.is_empty()
        || !spec.order.is_empty()
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || spec.distinct
    {
        return None;
    }
    let predicate = match (kind, conditions.as_slice(), spec.filter.as_slice()) {
        (JoinKind::Inner, [], [p]) => p,
        (JoinKind::Left | JoinKind::Right | JoinKind::Full | JoinKind::Inner, [p], []) => p,
        _ => return None,
    };
    let Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(a)),
        right: Expr::Column(ColumnRef::Column(b)),
        operator,
        ..
    } = predicate
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(Comparison::Eq) {
        return None;
    }
    let (base, derived) = if a.relation.0 == 0 { (a, b) } else { (b, a) };
    if base.relation.0 != 0
        || derived.relation.0 != 1
        || !base.column_type.sql_type.is_signed_integer()
        || base.column_type.sql_type != derived.column_type.sql_type
    {
        return None;
    }
    let ColumnIdentity::Output(field) = derived.identity else {
        return None;
    };
    let key = base.catalog_id()?.0;
    if !spec.projection.iter().all(|p| {
        matches!(&p.expression,Expr::Column(ColumnRef::Column(v))
        if v.relation.0==1 || v.catalog_id().is_some_and(|id|id.0==key))
    }) {
        return None;
    }
    Some(Request {
        key,
        field: field.0,
        kind: *kind,
    })
}

impl Request {
    // Preserving the table requires a complete walk. In the other
    // orientations only rows equal to the singleton key are needed.
    pub(super) fn full_scan_key(self) -> Option<u64> {
        matches!(self.kind, JoinKind::Full | JoinKind::Left).then_some(self.key)
    }

    pub(super) fn apply<C: PlanCatalog>(
        self,
        catalog: &C,
        root: &mut Node<C::Table, C::Index>,
        columns: Vec<sql_types::ColumnDesc>,
        filters: &mut Vec<Predicate>,
    ) -> Result<(), C::Error> {
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Query(row),
            condition,
            method,
        }, .. } = root
        else {
            return Ok(());
        };
        if !catalog.index_scans_enabled()
            || condition.lateral
            || !condition.on_probes.is_empty()
            || condition.parent_width != 0
        {
            return Ok(());
        }
        let Node { kind: OperatorKind::Scan {
            table,
            access: path,
        }, .. } = outer.as_mut()
        else {
            return Ok(());
        };
        let Node { kind: OperatorKind::Projection {
            input,
            expressions: Projection::Expressions { items, .. },
        }, .. } = &row.root
        else {
            return Ok(());
        };
        if !matches!(**input, Node { kind: OperatorKind::OneRow, .. }) {
            return Ok(());
        }
        let Some(Item::Constant(v, _)) = items.get(self.field) else {
            return Ok(());
        };
        let Some(value) = v.as_i64().ok().flatten() else {
            return Ok(());
        };
        let Some(index) = catalog
            .covering_index(table, &[self.key], &[self.key])?
            .filter(|p| !p.fetch_heap && p.positions == [0])
        else {
            return Ok(());
        };
        if matches!(self.kind, JoinKind::Full | JoinKind::Left) {
            // The full-join merge consumes a single constant key. Do
            // not skip evaluation of additional projected expressions.
            if items.len() != 1 {
                return Ok(());
            }
            match (self.kind, &*method) {
                (JoinKind::Full, JoinMethod::Merge { .. }) => {}
                (JoinKind::Left, JoinMethod::NestedLoop { probe: None }) => {
                    condition.reuse = InnerReuse::Materialize
                }
                _ => return Ok(()),
            }
            *path = super::merge_group::scan(index);
            return Ok(());
        }
        if !catalog.join_methods().nested_loop {
            return Ok(());
        }
        *path = ScanAccess::Secondary {
            index: index.storage,
            key: IndexSearch::Tuple(TupleSearch {
                heap: Some(HeapFetch::Member {
                    position: 0,
                    covered: true,
                }),
                bound: vec![ScalarValue::bigint(value)],
                comparison: Comparison::Eq,
                bitmap: false,
            }),
        };
        let count = items.len();
        let width = columns.len();
        let Node { kind: OperatorKind::Join {
            outer,
            inner: Inner::Query(row),
            mut condition,
            ..
        }, .. } = std::mem::replace(root, Node::draft(OperatorKind::OneRow))
        else {
            unreachable!()
        };
        condition.left_nulls = None;
        condition.output = if self.kind == JoinKind::Right {
            JoinOutput::PreserveLeft { null_width: width }
        } else {
            JoinOutput::Matches
        };
        condition.reuse = InnerReuse::Scan;
        // The only ON predicate is enforced by the exact equality bound.
        condition.predicates = Default::default();
        // request() only accepts an empty WHERE or this same single
        // equality for an implicit inner join.
        filters.clear();
        let join = Node::draft(OperatorKind::Join {
            outer: Box::new(row.root),
            inner: Inner::Query(Box::new(PhysicalPlan {
                root: *outer,
                output: sql_types::RowLayout::new(columns),
            })),
            condition,
            method: JoinMethod::NestedLoop { probe: None },
        });
        let items = (count..count + width)
            .chain(0..count)
            .map(|slot| Item::Forward(InputSlot(slot)))
            .collect();
        *root = Node::draft(OperatorKind::Projection {
            input: Box::new(join),
            expressions: Projection::from_items(items, 0),
        });
        Ok(())
    }
}

/// A strict comparison of two right columns rejects the null-extended
/// row from a one-row LEFT JOIN. Keep the comparison above the whole
/// right input, including any anti join that produced its rows.
pub(super) fn discard_unit<T, I>(root: &mut Node<T, I>, filters: &[Predicate]) {
    let [Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(a)),
        right: Expr::Column(ColumnRef::Column(b)),
        operator,
        ..
    }] = filters
    else {
        return;
    };
    if a.relation.0 != 1
        || b.relation.0 != 1
        || access::key_comparison(*operator) != Some(Comparison::Eq)
        || !a.column_type.sql_type.is_signed_integer()
        || !b.column_type.sql_type.is_signed_integer()
    {
        return;
    }
    let Node { kind: OperatorKind::Join {
        outer,
        inner: Inner::Query(branch),
        condition,
        method: JoinMethod::NestedLoop { probe: None },
    }, .. } = root
    else {
        return;
    };
    use physical_expr::PhysicalExprKind as Kind;
    if condition.lateral
        || condition.parent_width != 0
        || condition.left_nulls.is_some()
        || !matches!(
            condition.output,
            JoinOutput::PreserveLeft { .. } | JoinOutput::Matches
        )
        || !condition.on_probes.is_empty()
        || !condition.predicates.iter().all(|p| {
            let test = match p.kind() {
                Kind::Truth(e) => e.kind(),
                other => other,
            };
            matches!(test,Kind::Constant(v) if v==&ScalarValue::boolean(true))
        })
    {
        return;
    }
    let Node { kind: OperatorKind::Projection {
        input,
        expressions:
            Projection::Expressions {
                items: constants,
                memo_slots: 0,
                ..
            },
    }, .. } = outer.as_mut()
    else {
        return;
    };
    if !matches!(**input, Node { kind: OperatorKind::OneRow, .. }) || !constants.iter().all(|p| matches!(p, Item::Constant(..)))
    {
        return;
    }
    let Node { kind: OperatorKind::Projection {
        expressions:
            Projection::Expressions {
                items,
                memo_slots: 0,
                ..
            },
        ..
    }, .. } = &mut branch.root
    else {
        return;
    };
    if !items
        .iter()
        .all(|p| matches!(p, Item::Forward(_) | Item::Constant(..)))
    {
        return;
    }
    items.splice(0..0, constants.drain(..));
    *root = std::mem::replace(&mut branch.root, Node::draft(OperatorKind::OneRow));
}
