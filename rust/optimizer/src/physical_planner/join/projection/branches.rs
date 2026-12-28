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

//! Access paths determined by the projection of a complete join.
use super::Requirements;
use crate::{LogicalOperator, ScanBinding, Statistics, access, logical_plan::logical_scan};
use query::{ColumnIdentity, ColumnRef, Comparison, Expr, JoinKind, Predicate, RelationIndex};
use sql_types::{ColumnDesc, Oid};

#[derive(Clone)]
pub enum Branches {
    Indexed { keys: [u64; 3], indexes: [Oid; 3] },
    Qualified(Box<Qualified>),
    Range(Range),
}

#[derive(Clone)]
pub struct Range {
    pub key: u64,
    pub parameter: (usize, usize),
    pub comparison: Comparison,
    pub index: Oid,
    pub memoize: bool,
}

// The two correlated EXISTS scopes remain separate. Only witness
// rows can be deduplicated, never the candidate rows.
#[derive(Clone)]
pub struct Qualified {
    pub driver: u64,
    pub arms: [Arm; 2],
    pub candidates: [Oid; 2],
    pub bitmap: Oid,
    pub pair: Oid,
}
#[derive(Clone)]
pub struct Arm {
    pub candidate: u64,
    pub witness: u64,
    pub key: ColumnDesc,
    pub value: i64,
}
struct ArmInput<'a, 's> {
    candidate: &'a ScanBinding<'s>,
    witness: &'a ScanBinding<'s>,
    keys: [u64; 2],
    arm: Arm,
}

fn indexed(node: &LogicalOperator<'_>, spec: &Requirements<'_>) -> Option<[u64; 3]> {
    let [
        Predicate::NullTest {
            row_width: None,
            operand: Expr::Column(ColumnRef::Column(key)),
            negated: true,
        },
    ] = spec.filter
    else {
        return None;
    };
    if key.relation.0 != 2
        || !key.column_type.sql_type.is_signed_integer()
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || !spec.order.is_empty()
        || spec.distinct
    {
        return None;
    }
    let LogicalOperator::Join {
        kind: JoinKind::Inner,
        left,
        right,
        lock: None,
        conditions,
        on_probes,
        ..
    } = node
    else {
        return None;
    };
    let [test] = conditions.as_slice() else {
        return None;
    };
    if logical_scan(right).is_none()
        || !on_probes.is_empty()
        || access::join_equality(test, RelationIndex(2))?.0.relation.0 != 0
    {
        return None;
    }
    let LogicalOperator::Join {
        kind: JoinKind::Inner,
        left,
        right,
        lock: None,
        conditions,
        on_probes,
        ..
    } = &**left
    else {
        return None;
    };
    let [test] = conditions.as_slice() else {
        return None;
    };
    let (a, b) = access::join_equality(test, RelationIndex(1))?;
    if logical_scan(left).is_none()
        || logical_scan(right).is_none()
        || !on_probes.is_empty()
        || !a.column_type.sql_type.is_signed_integer()
    {
        return None;
    }
    // A covered probe can provide just its key. Keep the existing plan
    // when the parent needs any other attribute of that relation.
    if !spec.projection.iter().all(|t| match &t.expression {
        Expr::Column(ColumnRef::Column(v)) => {
            v.relation.0 != 1 || v.catalog_id().is_some_and(|id| id.0 == b)
        }
        Expr::SignedInteger { .. } | Expr::Literal(_) => true,
        _ => false,
    }) {
        return None;
    }
    Some([a.catalog_id()?.0, b, key.catalog_id()?.0])
}
fn scan<'a, 's>(node: &'a LogicalOperator<'s>) -> Option<&'a ScanBinding<'s>> {
    let LogicalOperator::Scan {
        table, lock: None, ..
    } = node
    else {
        return None;
    };
    (table.sampling.is_none()
        && table.index_hints.is_none()
        && table.partitions.is_none()
        && table.snapshot.is_none())
    .then_some(table)
}

fn join<'a, 's>(
    node: &'a LogicalOperator<'s>,
) -> Option<(
    &'a LogicalOperator<'s>,
    &'a LogicalOperator<'s>,
    &'a [Predicate],
)> {
    let LogicalOperator::Join {
        left,
        right,
        kind: JoinKind::Inner,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    else {
        return None;
    };
    if !on_probes.is_empty() {
        return None;
    }
    Some((left, right, conditions))
}

fn arm<'a, 's>(node: &'a LogicalOperator<'s>) -> Option<ArmInput<'a, 's>> {
    let LogicalOperator::Inline {
        input,
        lateral: false,
        row_presence: false,
        ..
    } = node
    else {
        return None;
    };
    let LogicalOperator::Project { input, columns, .. } = &**input else {
        return None;
    };
    let [target] = columns.as_slice() else {
        return None;
    };
    let Expr::Column(ColumnRef::Column(key)) = &target.expression else {
        return None;
    };
    let LogicalOperator::ScalarApply { outer, probes, .. } = &**input else {
        return None;
    };
    let LogicalOperator::Filter {
        input: outer,
        predicates,
    } = &**outer
    else {
        return None;
    };
    let [(id, crate::ScalarProbe::Rows(p))] = probes.as_slice() else {
        return None;
    };
    if !matches!(predicates.as_slice(),[Predicate::Exists{negated:false,query:Expr::Subquery{index,..}}] if index==id)
        || p.kind != query::SubqueryKind::Set
        || p.independent
        || !p.children.is_empty()
        || !p.order.is_empty()
        || p.limit.count.is_some()
        || p.limit.offset != 0
    {
        return None;
    }
    let candidate = scan(outer)?;
    let (first, other, []) = join(&p.input)? else {
        return None;
    };
    let witness = scan(first)?;
    scan(other)?;
    let [a, b] = p.predicates.as_slice() else {
        return None;
    };
    let ((parent, correlated), test) = crate::physical_planner::apply::pair::equality(a)
        .map(|e| (e, b))
        .or_else(|| crate::physical_planner::apply::pair::equality(b).map(|e| (e, a)))?;
    let Predicate::Compare {
        operator,
        left: Expr::Column(ColumnRef::Column(fixed)),
        right: Expr::SignedInteger { value, .. },
        ..
    } = test
    else {
        return None;
    };
    if parent.relation != key.relation
        || parent.identity != key.identity
        || fixed.relation.0 != 0
        || fixed.identity == correlated.identity
        || access::key_comparison(*operator) != Some(Comparison::Eq)
        || fixed.column_type.sql_type.builtin() != Some(sql_types::Oid::INT4)
        || i32::try_from(*value).is_err()
    {
        return None;
    }
    let keys = [fixed.catalog_id()?.0, correlated.catalog_id()?.0];
    let candidate_id = key.catalog_id()?.0;
    Some(ArmInput {
        candidate,
        witness,
        keys,
        arm: Arm {
            candidate: candidate_id,
            witness: keys[1],
            value: *value,
            key: key.column_type.clone(),
        },
    })
}

fn qualified<'a, 's>(
    node: &'a LogicalOperator<'s>,
    spec: &Requirements<'_>,
) -> Option<(u64, [ArmInput<'a, 's>; 2])> {
    if !spec.filter.is_empty()
        || !spec.order.is_empty()
        || spec.distinct
        || !spec.group_keys.is_empty()
        || !spec.group_sets.is_empty()
        || !spec.having.is_empty()
        || !spec
            .projection
            .iter()
            .all(|p| matches!(p.expression, Expr::Column(ColumnRef::Column(_))))
    {
        return None;
    }
    let (head, second, [y]) = join(node)? else {
        return None;
    };
    let (driver, first, [x]) = join(head)? else {
        return None;
    };
    scan(driver)?;
    let edge = |p: &Predicate, n| {
        let Predicate::Compare {
            operator,
            left: Expr::Column(ColumnRef::Column(a)),
            right: Expr::Column(ColumnRef::Column(b)),
            ..
        } = p
        else {
            return None;
        };
        let (a, b) = if a.relation.0 == 0 { (a, b) } else { (b, a) };
        if a.relation.0 != 0
            || b.relation != RelationIndex(n)
            || b.identity != ColumnIdentity::Output(query::OutputOrdinal(0))
            || a.column_type.sql_type != b.column_type.sql_type
            || !a.column_type.sql_type.is_signed_integer()
            || access::key_comparison(*operator) != Some(Comparison::Eq)
        {
            return None;
        }
        Some(a.catalog_id()?.0)
    };
    let id = edge(x, 1)?;
    if id != edge(y, 2)? {
        return None;
    }
    Some((id, [arm(first)?, arm(second)?]))
}
fn range(
    spec: &Requirements<'_>,
    node: &LogicalOperator<'_>,
) -> Option<(u64, (usize, usize), Comparison)> {
    let LogicalOperator::Join {
        right,
        kind: JoinKind::Left,
        conditions,
        on_probes,
        lock: None,
        ..
    } = node
    else {
        return None;
    };
    let LogicalOperator::Scan { relation, .. } = &**right else {
        return None;
    };
    if logical_scan(right).is_none()
        || !on_probes.is_empty()
        || !spec.filter.is_empty()
        || !spec.group_keys.is_empty()
    {
        return None;
    }
    let [
        test @ Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(a)),
            right: Expr::Column(ColumnRef::Column(b)),
            operator,
            ..
        },
    ] = conditions.as_slice()
    else {
        return None;
    };
    if !test.is_immutable()
        || !a.column_type.sql_type.is_signed_integer()
        || !b.column_type.sql_type.is_signed_integer()
    {
        return None;
    }
    use Comparison::*;
    let op = access::key_comparison(*operator)?;
    let (inner, outer, comparison) = if a.relation == *relation {
        (a, b, op)
    } else {
        (
            b,
            a,
            match op {
                Lt => Gt,
                Le => Ge,
                Gt => Lt,
                Ge => Le,
                _ => return None,
            },
        )
    };
    let ColumnIdentity::Output(field) = outer.identity else {
        return None;
    };
    if !matches!(comparison, Lt | Le | Gt | Ge)
        || inner.relation != *relation
        || outer.relation.0 >= relation.0
    {
        return None;
    }
    let key = inner.catalog_id()?.0;
    // Only the indexed column can be reconstructed without a heap visit.
    if !spec.projection.iter().all(|p| {
        matches!(&p.expression, Expr::Column(ColumnRef::Column(v))
                if v.relation.0 < relation.0
                    || v.relation == *relation && v.catalog_id() == inner.catalog_id())
    }) {
        return None;
    }
    Some((key, (outer.relation.0, field.0), comparison))
}

/// Locate the selected leaves again when binding IDs to input slots.
pub fn sources<'a, 's>(node: &'a LogicalOperator<'s>) -> Option<[[&'a ScanBinding<'s>; 2]; 2]> {
    fn sources<'a, 's>(node: &'a LogicalOperator<'s>) -> Option<[&'a ScanBinding<'s>; 2]> {
        let LogicalOperator::Inline { input, .. } = node else {
            return None;
        };
        let LogicalOperator::Project { input, .. } = input.as_ref() else {
            return None;
        };
        let LogicalOperator::ScalarApply { outer, probes, .. } = input.as_ref() else {
            return None;
        };
        let LogicalOperator::Filter { input, .. } = outer.as_ref() else {
            return None;
        };
        let [(_, crate::ScalarProbe::Rows(rows))] = probes.as_slice() else {
            return None;
        };
        let (first, _, _) = join(&rows.input)?;
        Some([scan(input)?, scan(first)?])
    }
    let (head, second, _) = join(node)?;
    let (_, first, _) = join(head)?;
    Some([sources(first)?, sources(second)?])
}

pub(super) fn select<C: Statistics>(
    catalog: &mut C,
    node: &LogicalOperator<'_>,
    spec: &Requirements<'_>,
    lookup: bool,
) -> Result<Option<Branches>, C::Error> {
    let methods = catalog.join_methods();
    if !methods.nested_loop || !catalog.index_scans_enabled() {
        return Ok(None);
    }
    if !lookup && !methods.hash && !methods.merge {
        if let Some(keys) = (!catalog.seqscan_enabled())
            .then(|| indexed(node, spec))
            .flatten()
        {
            let [a, b, c] = crate::physical_planner::partition::scans(catalog, node)?;
            let (Some(driver), Some(inner), Some(range)) = (
                catalog.positive_access(a, keys[0])?,
                catalog.positive_access(b, keys[1])?,
                catalog.positive_access(c, keys[2])?,
            ) else {
                return Ok(None);
            };
            return Ok(Some(Branches::Indexed {
                keys,
                indexes: [driver, inner, range],
            }));
        }
        if let Some((driver, [first, second])) = catalog
            .hash_aggregation_enabled()
            .then(|| qualified(node, spec))
            .flatten()
        {
            for source in [&first, &second] {
                catalog.prepare_access(source.candidate, &[])?;
                catalog.prepare_access(source.witness, &[])?;
            }
            let (Some(a), Some(b), Some(bitmap), Some(pair)) = (
                catalog.strict_point_access(first.candidate, first.arm.candidate)?,
                catalog.strict_point_access(second.candidate, second.arm.candidate)?,
                catalog.bitmap_path(first.witness, first.keys[0], false)?,
                catalog.ordered_access(second.witness, &second.keys, &second.keys, false)?,
            ) else {
                return Ok(None);
            };
            if pair.fetch_heap || pair.positions != [0, 1] {
                return Ok(None);
            }
            return Ok(Some(Branches::Qualified(Box::new(Qualified {
                driver,
                arms: [first.arm, second.arm],
                candidates: [a, b],
                bitmap,
                pair: pair.index,
            }))));
        }
    }
    if let Some((key, parameter, comparison)) = range(spec, node) {
        let LogicalOperator::Join { right, .. } = node else {
            unreachable!()
        };
        let LogicalOperator::Scan { table, .. } = right.as_ref() else {
            unreachable!()
        };
        catalog.prepare_access(table, &[])?;
        if let Some(index) = catalog.strict_point_access(table, key)? {
            return Ok(Some(Branches::Range(Range {
                key,
                parameter,
                comparison,
                index,
                memoize: catalog.memoize_enabled(),
            })));
        }
    }
    Ok(None)
}
