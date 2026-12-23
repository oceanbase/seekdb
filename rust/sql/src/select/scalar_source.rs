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

//! Turn an immutable, single-valued FROM function into a one-row
//! projection. Keep an outer join's nullable projection at the join.
use super::constant_value;
use query::{
    ColumnIdentity, ColumnRef, Expr, JoinKind, Predicate, Query, RangeTableEntry as Entry,
    RelationIndex, Source, SourceId, Sources, TargetEntry,
};
use sql_types::postgres::routines::Volatility;
use std::borrow::Cow;

fn evaluate(entry: &Entry<'_>) -> Option<Expr> {
    let Entry::Generator {
        columns,
        argument:
            Expr::Call {
                sql: Some(def),
                operands,
                return_type,
                ..
            },
        ordinality: false,
        function_source: true,
        cast: false,
        ..
    } = entry
    else {
        return None;
    };
    if columns.len() != 1
        || !return_type.is_signed_integer()
        || return_type.is_domain()
        || def.volatility != Volatility::Immutable
        || def.returns_set
        || !def.notices.is_empty()
        || !operands.iter().all(|arg| constant_value(arg).is_some())
    {
        return None;
    }
    // The bound inline expression already enforces the function's strictness,
    // argument mapping, and error-context requirements.
    let body = def.inline(operands)?;
    let value = constant_value(&body)?.as_i64().ok()??;
    let length = value.to_string().len() as i16;
    let result = Expr::SignedInteger {
        value,
        length,
        precision: length - i16::from(value < 0),
    };
    (result.sql_type()?.oid() == return_type.oid()).then_some(result)
}

fn single<'s>(source: &Entry<'s>, expression: Expr) -> Option<Entry<'s>> {
    let Entry::Generator {
        columns,
        alias,
        generated_id,
        ..
    } = source
    else {
        return None;
    };
    let name: Cow<'s, [u8]> = Cow::Owned(columns.first()?.clone());
    let target = TargetEntry {
        sql_type: expression.sql_type(),
        expression,
        source_name: name.clone(),
        original_name: None,
        display_name: name,
        from_star: false,
        explicit_alias: true,
        parameter_template: None,
    };
    let query = Query {
        options: Default::default(),
        hints: Default::default(),
        lock: None,
        lock_targets: Vec::new(),
        output_target: None,
        projection: vec![target],
        relations: Vec::new(),
        sources: Sources {
            nodes: Vec::new(),
            roots: Vec::new(),
        },
        filter: Vec::new(),
        named_window_columns: Vec::new(),
        grouping: None,
        having: Vec::new(),
        warnings: Vec::new(),
        order: Vec::new(),
        limit: None,
        subqueries: Vec::new(),
        common_tables: Vec::new(),
        set: None,
    };
    Some(Entry::Derived {
        query: Box::new(query),
        alias: alias.clone(),
        column_aliases: columns.iter().cloned().map(Cow::Owned).collect(),
        lateral: false,
        joined: false,
        anonymous_id: *generated_id,
        snapshot: None,
        hybrid_search: false,
    })
}

fn plain(q: &Query<'_>) -> bool {
    q.set.is_none()
        && q.lock.is_none()
        && q.order.is_empty()
        && q.grouping.is_none()
        && q.having.is_empty()
        && q.subqueries.is_empty()
        && q.common_tables.is_empty()
        && q.named_window_columns.is_empty()
        && q.output_target.is_none()
        && !q.options.straight_join
        && !q.options.distinct
        && q.limit.is_none()
}

// Only a direct single-field reference can be substituted. Whole-row,
// grouped and correlated users keep the original row shape.
fn remove(q: &mut Query<'_>, value: &Expr) -> Option<()> {
    // A single scalar value compared with a one-row subquery has
    // the same truth value for ANY and ALL. Keep the bound operator.
    if let [sub] = q.subqueries.as_slice() {
        if plain(sub)
            && sub.filter.is_empty()
            && sub.relations.is_empty()
            && q.projection
                .iter()
                .all(|p| matches!(p.expression, Expr::Column(ColumnRef::Column(_))))
            && matches!(q.relations.as_slice(), [Entry::Table(_), _])
            && q.sources.roots.len() == 2
        {
            if let (
                [target],
                [Predicate::Compare {
                    left: Expr::Column(_),
                    right,
                    ..
                }],
            ) = (sub.projection.as_slice(), q.filter.as_mut_slice())
            {
                if matches!(&*right,Expr::Quantified{query,..} if matches!(**query,Expr::Subquery{index:0,width:1,..}))
                    && matches!(target.expression, Expr::SignedInteger { .. })
                {
                    *right = target.expression.clone();
                    q.subqueries.clear();
                }
            }
        }
    }
    if !plain(q)
        || !q.projection.iter().all(|p| {
            matches!(
                p.expression,
                Expr::Column(ColumnRef::Column(_)) | Expr::SignedInteger { .. }
            ) || matches!(&p.expression, Expr::Call{..} if !p.expression.depends_on_row())
        })
    {
        return None;
    }
    let mut filters = q.filter.clone();
    let index = match q.relations.as_slice() {
        [_] if q.filter.is_empty() => 0,
        [Entry::Table(_), _] => {
            if let Some(node) = q.sources.single_root() {
                let Source::Join {
                    kind: JoinKind::Inner,
                    conditions,
                    keys,
                    ..
                } = node
                else {
                    return None;
                };
                if !keys.is_empty() {
                    return None;
                }
                filters.extend_from_slice(conditions);
            } else if q.sources.roots.len() != 2 {
                return None;
            }
            1
        }
        _ => return None,
    };
    if filters
        .iter()
        .any(|p| !matches!(p, Predicate::Compare { .. }))
    {
        return None;
    }
    let mut valid = true;
    let mut replace = |v: query::Var, level: usize| {
        if level != 0 || v.relation.0 != index {
            return None;
        }
        if !matches!(v.identity,ColumnIdentity::Output(i) if i.0==0) {
            valid = false;
            return None;
        }
        Some(value.clone())
    };
    let targets = q
        .projection
        .iter()
        .map(|p| {
            let mut e = p.expression.clone();
            e.substitute_columns(&mut replace);
            e
        })
        .collect::<Vec<_>>();
    for p in &mut filters {
        p.substitute_columns(&mut replace);
        if let Predicate::Compare {
            left,
            right,
            operator,
            ..
        } = p
        {
            if matches!(left, Expr::SignedInteger { .. })
                && matches!(right, Expr::Column(_))
                && left.sql_type() == right.sql_type()
                && operator.operation() == Some(query::Comparison::Eq)
            {
                std::mem::swap(left, right);
            }
        }
    }
    if !valid {
        return None;
    }
    for (p, e) in q.projection.iter_mut().zip(targets) {
        p.expression = e;
    }
    q.filter = filters;
    q.relations.pop();
    q.sources.nodes.clear();
    q.sources.roots.clear();
    if index == 1 {
        q.sources
            .nodes
            .push((SourceId(0), Source::Table(RelationIndex(0))));
        q.sources.roots.push(SourceId(0));
    }
    Some(())
}

pub(super) fn fold(q: &mut Query<'_>) {
    let mut tail = None;
    let last = q.relations.len().checked_sub(1);
    for (i, entry) in q.relations.iter_mut().enumerate() {
        let value = if let Entry::Derived {
            query,
            lateral: false,
            snapshot: None,
            hybrid_search: false,
            ..
        } = entry
        {
            let direct = matches!(query.relations.as_slice(), [Entry::Generator { .. }]);
            fold(query);
            if !direct || !plain(query) || !query.relations.is_empty() || !query.filter.is_empty() {
                continue;
            }
            let [field] = query.projection.as_slice() else {
                continue;
            };
            if !matches!(field.expression, Expr::SignedInteger { .. }) {
                continue;
            }
            field.expression.clone()
        } else {
            let Some(value) = evaluate(entry) else {
                continue;
            };
            let Some(one) = single(entry, value.clone()) else {
                continue;
            };
            *entry = one;
            value
        };
        if Some(i) == last {
            tail = Some(value);
        }
    }
    if let Some(value) = tail {
        remove(q, &value);
    }
}
