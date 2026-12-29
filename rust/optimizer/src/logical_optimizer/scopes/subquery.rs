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

//! Convert existence tests over a single correlated key. The parent keeps
//! its range number and the inner table remains the next authorized scan.

use super::{Catalog, simple};
use crate::logical_plan::scope::{Operand, Scope};
use query::{
    ColumnRef, Comparison, ComparisonType, Expr, JoinKind, Predicate, RelationIndex, Source,
    SourceId, SubqueryKind,
};
use sql_types::{Oid, postgres::builtins::procedure::COUNT_STAR};

fn correlation(p: &Predicate) -> Option<u64> {
    let Predicate::Compare {
        left,
        operator,
        right,
        comparison_type: ComparisonType::Value,
    } = p
    else {
        return None;
    };
    if crate::access::key_comparison(*operator) != Some(Comparison::Eq) || !p.is_immutable() {
        return None;
    }
    let (local, outer) = match (left, right) {
        (
            Expr::Column(ColumnRef::Column(v)),
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(o),
            },
        )
        | (
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(o),
            },
            Expr::Column(ColumnRef::Column(v)),
        ) => (v, o),
        _ => return None,
    };
    let local_type = &local.column_type.sql_type;
    if local.relation.0 != 0
        || outer.relation.0 != 0
        || *local_type != outer.column_type.sql_type
        || !matches!(
            local_type.builtin(),
            Some(Oid::INT2 | Oid::INT4 | Oid::INT8)
        )
    {
        return None;
    }
    Some(local.catalog_id()?.0)
}

// Only COUNT(*) measures existence. NULL arguments, filters, grouped
// counts and offsets require the original scalar aggregate.
fn count_test(p: &Predicate) -> Option<bool> {
    let Predicate::Compare {
        left:
            Expr::Subquery {
                index: 0,
                kind: SubqueryKind::Scalar,
                ..
            },
        operator,
        right: Expr::SignedInteger { value, .. },
        comparison_type: ComparisonType::Value,
    } = p
    else {
        return None;
    };
    use Comparison::*;
    match (crate::access::key_comparison(*operator)?, *value) {
        (Gt | Ne, 0) | (Ge, 1) => Some(false),
        (Eq | Le, 0) | (Lt, 1) => Some(true),
        _ => None,
    }
}

pub(super) fn pull_up<C: Catalog>(catalog: C, q: &mut Scope<'_>) -> Result<(), C::Error> {
    let [child] = q.apply.as_slice() else {
        return Ok(());
    };
    if !simple::plain(q)
        || !simple::scan(q)
        || !q
            .output
            .columns
            .iter()
            .all(|p| simple::integer(&p.expression))
        || !simple::plain(child)
        || !simple::scan(child)
        || !child.apply.is_empty()
    {
        return Ok(());
    }
    let Some(at) = q.predicates.iter().position(|p| !simple::restriction(p)) else {
        return Ok(());
    };
    if !q.predicates[at + 1..].iter().all(simple::restriction) {
        return Ok(());
    }
    let [target] = child.output.columns.as_slice() else {
        return Ok(());
    };
    let (negated, count) = match (&q.predicates[at], &target.expression) {
        (
            Predicate::Exists {
                query: Expr::Subquery { index: 0, .. },
                negated,
            },
            Expr::SignedInteger { .. } | Expr::Column(_),
        ) => (*negated, false),
        (p, Expr::Aggregate(a))
            if !a.distinct
                && a.filter.is_none()
                && a.order.is_empty()
                && a.ordered_alias.is_none()
                && a.arguments.is_empty()
                && a.function.is_some_and(|f| f.oid == COUNT_STAR) =>
        {
            let Some(negated) = count_test(p) else {
                return Ok(());
            };
            (negated, true)
        }
        _ => return Ok(()),
    };
    let Some(edge) = child
        .predicates
        .iter()
        .position(|p| !simple::restriction(p))
    else {
        return Ok(());
    };
    let Some(key) = correlation(&child.predicates[edge]) else {
        return Ok(());
    };
    if !child.predicates[edge + 1..].iter().all(simple::restriction) {
        return Ok(());
    }
    let Operand::Scan(t) = &child.input.operands[0] else {
        return Ok(());
    };
    if !catalog.repeatable_scan(t.id, t.only)? || (count && !catalog.count_star_equivalent()?) {
        return Ok(());
    }
    // A semi join may become an ordinary join only under a strict unique
    // equality. Otherwise retain semi semantics even for a positive count.
    if !negated && !catalog.strict_join_key(t.id, t.only, &[key])? {
        if count {
            let Predicate::Compare {
                left: Expr::Subquery { display_width, .. },
                ..
            } = &q.predicates[at]
            else {
                unreachable!()
            };
            q.predicates[at] = Predicate::Exists {
                negated: false,
                query: Expr::Subquery {
                    index: 0,
                    width: 1,
                    kind: SubqueryKind::Set,
                    return_type: Some(Oid::BOOL.sql_type()),
                    nullable: true,
                    display_width: *display_width,
                },
            };
            let target = &mut q.apply[0].output.columns[0];
            target.expression = Expr::SignedInteger {
                value: 1,
                length: 1,
                precision: 1,
            };
            target.sql_type = target.expression.sql_type();
        }
        return Ok(());
    }
    let mut inner = q.apply.pop().unwrap();
    inner.predicates.swap(0, edge);
    for pred in &mut inner.predicates {
        pred.substitute_columns(&mut |mut v, level| {
            v.relation = RelationIndex(usize::from(level == 0));
            Some(Expr::Column(ColumnRef::Column(v)))
        });
    }
    q.predicates.remove(at);
    q.input.operands.append(&mut inner.input.operands);
    q.input.joins.nodes = vec![
        (SourceId(0), Source::Table(RelationIndex(0))),
        (SourceId(1), Source::Table(RelationIndex(1))),
        (
            SourceId(2),
            Source::Join {
                kind: if negated {
                    JoinKind::Anti
                } else {
                    JoinKind::Inner
                },
                left: SourceId(0),
                right: SourceId(1),
                conditions: inner.predicates,
                keys: Vec::new(),
                using_alias: None,
            },
        ),
    ];
    q.input.joins.roots = vec![SourceId(2)];
    Ok(())
}

// Two identical conjuncts over the same snapshot can share one probe.
// Restrict this to two dedicated subqueries so no other index needs remapping.
pub(super) fn coalesce<'sql, C: Catalog>(
    catalog: C,
    q: &mut Scope<'sql>,
    discarded: &mut Vec<crate::ScanBinding<'sql>>,
) -> Result<(), C::Error> {
    let [a, b] = q.apply.as_slice() else {
        return Ok(());
    };
    let [
        Predicate::Exists {
            query: Expr::Subquery { index: 0, .. },
            negated: x,
        },
        Predicate::Exists {
            query: Expr::Subquery { index: 1, .. },
            negated: y,
        },
    ] = q.predicates.as_slice()
    else {
        return Ok(());
    };
    let probe = |child: &Scope<'_>| {
        simple::plain(child)
            && simple::scan(child)
            && child.apply.is_empty()
            && matches!(child.output.columns.as_slice(), [p] if matches!(p.expression, Expr::SignedInteger { .. }))
    };
    if x != y
        || !simple::plain(q)
        || !simple::scan(q)
        || !q
            .output
            .columns
            .iter()
            .all(|p| simple::integer(&p.expression))
        || !probe(a)
        || !probe(b)
        || a.predicates != b.predicates
        || !a
            .predicates
            .iter()
            .all(|p| simple::restriction(p) || correlation(p).is_some())
    {
        return Ok(());
    }
    let (Operand::Scan(left), Operand::Scan(right)) = (&a.input.operands[0], &b.input.operands[0])
    else {
        return Ok(());
    };
    if left.id == right.id
        && left.only == right.only
        && catalog.repeatable_scan(left.id, left.only)?
    {
        q.predicates.pop();
        let mut child = q.apply.pop().unwrap();
        let Some(Operand::Scan(table)) = child.input.operands.pop() else {
            unreachable!()
        };
        discarded.push(table);
    }
    Ok(())
}
