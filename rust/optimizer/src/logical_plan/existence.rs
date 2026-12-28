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

//! Pull correlations out of EXISTS filters while the original query
//! levels and relation identities are still available.
use super::{simple_exists_projection, simple_subquery};
use query::{
    ColumnIdentity, ColumnRef, Comparison, Expr, JoinKind, OutputOrdinal, Predicate, Query,
    RangeTableEntry, RelationIndex, RelationRef, Source, SubqueryKind, Var,
};

fn equality(p: &Predicate) -> bool {
    matches!(p, Predicate::Compare { left, operator, right, .. }
        if operator.operation() == Some(Comparison::Eq) && operator.is_immutable()
        && [left, right].iter().all(|e| e.sql_type().is_some_and(|t| t.is_signed_integer())))
}

fn local_sources(q: &Query<'_>) -> bool {
    simple_subquery(q) && simple_exists_projection(q) && !q.options.distinct
        && q.projection.len() == 1 && q.common_tables.is_empty()
        && q.sources.nodes.iter().all(|(_,source)| match source {
            Source::Table(_) => true,
            Source::Join {conditions, kind: JoinKind::Left | JoinKind::Inner, keys, ..} =>
                keys.is_empty() && conditions.iter().all(|p| equality(p)
                    && matches!(p, Predicate::Compare { left: Expr::Column(_),right: Expr::Column(_),.. })),
            _ => false,
        })
        && q.relations.iter().all(|r| match r {
            RangeTableEntry::Table(t) => t.sampling.is_none() && t.snapshot.is_none(),
            RangeTableEntry::Derived {query, lateral:false, snapshot:None,..} =>
                query.filter.is_empty() && matches!(query.projection.as_slice(),[item] if matches!(item.expression, Expr::Column(_)))
                && local_sources(query),
            _ => false,
        })
}

// When the parent can match only a non-null projected key, an inner
// extension yielding NULL there need not be produced by the derived table.
fn reject_null_extensions(q: &mut Query<'_>) {
    for (_, source) in &q.sources.nodes {
        let Source::Join {
            right,
            kind: JoinKind::Left | JoinKind::Inner,
            conditions,
            ..
        } = source
        else {
            continue;
        };
        let Some(Source::Table(i)) = q.sources.get(*right) else {
            continue;
        };
        let Some(RangeTableEntry::Derived { query, .. }) = q.relations.get_mut(i.0) else {
            continue;
        };
        let referenced = |e: &Expr| {
            matches!(e,Expr::Column(ColumnRef::Column(v))
            if v.relation==*i && v.identity == ColumnIdentity::Output(OutputOrdinal(0)))
        };
        if !conditions.iter().any(|p| matches!(p,Predicate::Compare {left,right,..} if referenced(left)||referenced(right))) {
            continue;
        }
        let Expr::Column(ColumnRef::Column(key)) = &query.projection[0].expression else {
            continue;
        };
        let Some(root) = query.sources.root_id() else {
            continue;
        };
        let Some(Source::Join {
            right,
            kind: JoinKind::Left,
            ..
        }) = query.sources.get(root)
        else {
            continue;
        };
        if matches!(query.sources.get(*right),Some(Source::Table(r)) if *r==key.relation) {
            if let Some((_, Source::Join { kind, .. })) =
                query.sources.nodes.iter_mut().find(|(id, _)| *id == root)
            {
                *kind = JoinKind::Inner;
            }
        }
    }
}

/// Project just the local key of an independent joined input. NOT EXISTS
/// must compare this output, not a possibly null-extended base-table slot.
pub(super) fn pull_up(q: &mut Query<'_>) -> Option<Predicate> {
    let [Predicate::Exists {
        query: Expr::Subquery { index: 0, .. },
        negated: true,
    }] = q.filter.as_slice()
    else {
        return None;
    };
    let [child] = q.subqueries.as_mut_slice() else {
        return None;
    };
    if q.relations.len() != 1 || child.relations.len() < 2 || !local_sources(child) {
        return None;
    }
    let [predicate] = child.filter.as_slice() else {
        return None;
    };
    if !equality(predicate) {
        return None;
    }
    let mut predicate = predicate.clone();
    let Predicate::Compare { left, right, .. } = &mut predicate else {
        return None;
    };
    let field = match (left, right) {
        (
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(_),
            },
            field @ Expr::Column(_),
        )
        | (
            field @ Expr::Column(_),
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(_),
            },
        ) => field,
        _ => return None,
    };
    let Expr::Column(ColumnRef::Column(mut key)) = field.clone() else {
        return None;
    };
    key.identity = ColumnIdentity::Output(OutputOrdinal(0));
    key.relation = RelationIndex(0);
    key.generated = false;
    child.projection[0].sql_type = Some(key.column_type.sql_type.clone());
    child.projection[0].expression = std::mem::replace(field, Expr::Column(ColumnRef::Column(key)));
    child.filter.clear();
    reject_null_extensions(child);
    Some(predicate)
}

fn single_scan<'a, 'sql>(q: &'a Query<'sql>) -> Option<&'a RelationRef<'sql>> {
    let [RangeTableEntry::Table(table)] = q.relations.as_slice() else {
        return None;
    };
    (matches!(q.sources.single_root()?, Source::Table(RelationIndex(0)))
        && !table.returning_image
        && table.sampling.is_none()
        && table.snapshot.is_none()
        && table.partitions.is_none()
        && table.index_hints.is_none()
        && q.hints.items.is_empty()
        && q.common_tables.is_empty()
        && q.named_window_columns.is_empty()
        && q.lock.is_none()
        && q.grouping.is_none()
        && q.having.is_empty()
        && q.set.is_none()
        && !q.options.straight_join
        && !q.options.calc_found_rows
        && !q.options.distinct
        && q.limit.is_none())
    .then_some(table)
}

fn integer_equality(operator: query::ComparisonOperator, left: &Var, right: &Var) -> bool {
    use sql_types::Oid;
    crate::access::key_comparison(operator) == Some(Comparison::Eq)
        && operator.is_immutable()
        && [left, right]
            .iter()
            .all(|v| v.relation == RelationIndex(0) && v.catalog_id().is_some() && !v.generated)
        && matches!(
            left.column_type.sql_type.builtin(),
            Some(Oid::INT2 | Oid::INT4 | Oid::INT8)
        )
        && left.column_type.sql_type == right.column_type.sql_type
}

/// EXISTS (B WHERE A.x IN (SELECT C.x WHERE C.y = B.y)) needs a witness
/// for both equalities on the same C row. In a positive filter, FALSE and
/// UNKNOWN both reject the candidate, and duplicate witnesses are immaterial.
/// Let the independent IN chain build B.y first, then the surviving C.x.
pub(super) fn pull_up_membership<C: crate::PlanCatalog>(
    q: &mut Query<'_>,
    catalog: &C,
) -> Result<bool, C::Error> {
    let [Predicate::Exists {
        query:
            Expr::Subquery {
                index: 0,
                width: 1,
                kind: SubqueryKind::Set,
                ..
            },
        negated: false,
    }] = q.filter.as_slice()
    else {
        return Ok(false);
    };
    let [middle] = q.subqueries.as_slice() else {
        return Ok(false);
    };
    let [inner] = middle.subqueries.as_slice() else {
        return Ok(false);
    };
    let [Predicate::Compare {
        operator,
        comparison_type: query::ComparisonType::Value,
        left:
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(subject),
            },
        right: Expr::Quantified {
            query: set,
            any: true,
        },
    }] = middle.filter.as_slice()
    else {
        return Ok(false);
    };
    let [target] = inner.projection.as_slice() else {
        return Ok(false);
    };
    let Expr::Column(ColumnRef::Column(key)) = &target.expression else {
        return Ok(false);
    };
    let [Predicate::Compare {
        operator: correlation,
        comparison_type: query::ComparisonType::Value,
        left,
        right,
    }] = inner.filter.as_slice()
    else {
        return Ok(false);
    };
    let (local, parent) = match (left, right) {
        (
            Expr::Column(ColumnRef::Column(local)),
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(parent),
            },
        )
        | (
            Expr::OuterColumn {
                levels: 1,
                value: ColumnRef::Column(parent),
            },
            Expr::Column(ColumnRef::Column(local)),
        ) => (local, parent),
        _ => return Ok(false),
    };
    let (Some(driver), Some(build), Some(lookup)) =
        (single_scan(q), single_scan(middle), single_scan(inner))
    else {
        return Ok(false);
    };
    let methods = catalog.join_methods();
    if !matches!(
        set.as_ref(),
        Expr::Subquery {
            index: 0,
            width: 1,
            kind: SubqueryKind::Set,
            ..
        }
    ) || !integer_equality(*operator, subject, key)
        || !integer_equality(*correlation, local, parent)
        || !inner.subqueries.is_empty()
        || !inner.order.is_empty()
        || !middle.order.is_empty()
        || !simple_exists_projection(middle)
        || middle.projection.len() != 1
        || q.projection
            .iter()
            .map(|t| &t.expression)
            .chain(q.order.iter().map(|k| &k.expression))
            .any(|e| !e.is_immutable() || e.references_outer() || e.contains_set_returning_call())
        || catalog.locks_rows()
        || catalog.join_search().is_none()
        || !methods.hash
        || !methods.materialize
        || [driver, build, lookup]
            .into_iter()
            .any(|t| !catalog.can_reorder_scan(t))
    {
        return Ok(false);
    }
    // The projected C keys accumulate while the B set is live. Charge
    // both as full single-key builds even when duplicate keys are likely.
    let (Some(rows), Some(candidates), Some(budget)) = (
        catalog.estimated_rows(build)?,
        catalog.estimated_rows(lookup)?,
        catalog.work_mem_bytes(),
    ) else {
        return Ok(false);
    };
    if catalog.single_key_build_bytes(rows.ceil() as usize)
        + catalog.single_key_build_bytes(candidates.ceil() as usize)
        > budget as f64
    {
        return Ok(false);
    }

    let outer_test = Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(subject.clone())),
        operator: *operator,
        comparison_type: query::ComparisonType::Value,
        right: Expr::Quantified {
            query: set.clone(),
            any: true,
        },
    };
    let parent_key = Expr::Column(ColumnRef::Column(parent.clone()));
    let inner_test = Predicate::Compare {
        left: Expr::Column(ColumnRef::Column(local.clone())),
        operator: *correlation,
        comparison_type: query::ComparisonType::Value,
        right: Expr::Quantified {
            query: Box::new(Expr::Subquery {
                index: 0,
                kind: SubqueryKind::Set,
                width: 1,
                nullable: true,
                return_type: parent_key.sql_type(),
                display_width: parent_key.width(),
            }),
            any: true,
        },
    };

    // Move the complete authorized blocks. Both new sublinks are the
    // only child of their respective block and retain index zero.
    let mut middle = q.subqueries.pop().unwrap();
    let mut inner = middle.subqueries.pop().unwrap();
    middle.projection[0].sql_type = parent_key.sql_type();
    middle.projection[0].expression = parent_key;
    middle.filter.clear();
    inner.filter[0] = inner_test;
    inner.subqueries.push(middle);
    q.filter[0] = outer_test;
    q.subqueries.push(inner);
    Ok(true)
}
