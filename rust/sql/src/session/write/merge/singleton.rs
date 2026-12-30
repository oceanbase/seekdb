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

//! A one-row VALUES input has the same key for every anti-join probe.
//! Inline immutable keys before constraint exclusion. A strict equality
//! gives the action selector a reliable witness for a missing target.
use query::{ColumnIdentity, ColumnRef, Expr, JoinKind, Predicate, RangeTableEntry, Source};

pub(in crate::session::write) fn inline_values(
    q: &mut query::Query<'_>,
) -> Option<()> {
    let [source, RangeTableEntry::Table(_)] = q.relations.as_slice() else {
        return None;
    };
    let cells = match source {
        RangeTableEntry::Values {
            column_types,
            cells,
            generated: None,
        } if column_types.len() == cells.len() => cells.iter().collect::<Vec<_>>(),
        RangeTableEntry::Derived {
            query,
            lateral: false,
            ..
        } if query.options.values_list
            && query.relations.is_empty()
            && query.set.is_none()
            && query.limit.is_none()
            && query.filter.is_empty() =>
        {
            query
                .projection
                .iter()
                .map(|item| &item.expression)
                .collect()
        }
        _ => return None,
    };
    let id = q.sources.root_id()?;
    let (
        _,
        Source::Join {
            kind: kind @ JoinKind::Anti,
            conditions,
            ..
        },
    ) = q.sources.nodes.iter_mut().find(|(key, _)| *key == id)?
    else {
        return None;
    };
    let mut terms = conditions.clone();
    for predicate in &mut terms {
        let Predicate::Compare {
            left: Expr::Column(ColumnRef::Column(l)),
            right,
            operator,
            ..
        } = predicate
        else {
            return None;
        };
        let Expr::Column(ColumnRef::Column(r)) = right else {
            return None;
        };
        if optimizer::access::key_comparison(*operator) != Some(query::Comparison::Eq)
            || l.relation.0 != 1
            || r.relation.0 != 0
        {
            return None;
        }
        let ColumnIdentity::Output(query::OutputOrdinal(i)) = r.identity else {
            return None;
        };
        let cell = *cells.get(i)?;
        if !cell.is_immutable()
            || cell.try_return_type() != Some(&r.column_type.sql_type)
            || l.column_type.sql_type != r.column_type.sql_type
            || crate::select::constant_value(cell)?.is_null()
        {
            return None;
        }
        *right = cell.clone();
    }
    let Predicate::Compare { left: Expr::Column(key), .. } = terms.first()? else {
        return None;
    };
    // Every match has a non-NULL key. Only the null-extended row can
    // trigger WHEN NOT MATCHED, even if several targets match the key.
    *kind = JoinKind::Left;
    // The ON expression is bound below the join. Its copy in WHERE
    // references the nullable output of the newly created left join.
    let mut output = key.clone();
    output.extend_null();
    q.filter.insert(0, Predicate::NullTest { row_width: None, operand: Expr::Column(output), negated: false });
    *conditions = terms;
    Some(())
}
