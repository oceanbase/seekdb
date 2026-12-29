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
use crate::logical_plan::scan_at;
use crate::{LogicalOperator, access};
use query::{ColumnIdentity, ColumnRef, Comparison, Expr, JoinKind, Predicate, RelationIndex};

#[derive(Clone)]
pub struct Pulled {
    pub probe: u64,
    pub build: u64,
    pub filter: Predicate,
    pub propagated: Predicate,
    pub recheck: Predicate,
}

pub(super) fn split<'a, 's>(
    node: &'a LogicalOperator<'s>,
    expected: JoinKind,
) -> Option<(
    &'a LogicalOperator<'s>,
    &'a LogicalOperator<'s>,
    &'a [Predicate],
)> {
    let LogicalOperator::Join {
        left,
        right,
        kind,
        conditions,
        on_probes,
        lock: None,
        ..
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

impl Pulled {
    pub(super) fn choose(node: &LogicalOperator<'_>, filters: &[Predicate]) -> Option<Self> {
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
        if !matches!(last, LogicalOperator::Inline { lateral: true, .. }) {
            return None;
        }
        let (a, joined, [link]) = split(base, JoinKind::Left)? else {
            return None;
        };
        let (b, derived, [equated]) = split(joined, JoinKind::Inner)? else {
            return None;
        };
        let LogicalOperator::Inline {
            input,
            lateral: false,
            row_presence: false,
            ..
        } = derived
        else {
            return None;
        };
        let LogicalOperator::Project {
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
        if !scan_at(a, 0)
            || !scan_at(b, 1)
            || !scan_at(c, 0)
            || !scan_at(d, 1)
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
}
