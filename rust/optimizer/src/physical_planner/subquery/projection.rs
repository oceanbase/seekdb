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

//! Nullability proofs for membership across derived groups and joins.
use crate::{LogicalOperator, Statistics, SubqueryTest, access};
use query::{ColumnRef, Expr, Predicate};

pub enum Projected {
    Hash,
    Merge { preserved_required: bool },
    Group { required: bool },
}

pub(super) fn right_keys(plan: &LogicalOperator<'_>, filters: &[Predicate]) -> Option<(u64, Expr)> {
    let LogicalOperator::SubqueryFilter {
        outer,
        inner,
        predicates,
        test,
        negated: false,
        ..
    } = plan
    else {
        return None;
    };
    if !predicates.is_empty()
        || ![outer, inner]
            .iter()
            .all(|p| matches!(p.as_ref(), LogicalOperator::Scan { lock: None, .. }))
        || filters.is_empty()
        || filters
            .iter()
            .any(|p| !p.is_immutable() || p.any_child(Expr::references_outer))
    {
        return None;
    }
    let SubqueryTest::Quantified {
        left: Expr::Column(ColumnRef::Column(subject)),
        operator,
        right,
        any: true,
    } = test.as_ref()
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(query::Comparison::Eq)
        || !subject.column_type.sql_type.is_signed_integer()
        || !right.sql_type()?.is_signed_integer()
        || !right.is_immutable()
    {
        return None;
    }
    let mut independent = true;
    let mut key = right.clone();
    key.substitute_columns(&mut |v, levels| match levels {
        0 => None,
        1 => {
            independent = false;
            None
        }
        _ => Some(Expr::OuterColumn {
            levels: levels - 1,
            value: ColumnRef::Column(v),
        }),
    });
    independent.then_some((subject.catalog_id()?.0, key))
}

fn column(expr: &Expr) -> Option<u64> {
    let Expr::Column(ColumnRef::Column(v)) = expr else {
        return None;
    };
    (v.relation.0 == 0).then_some(v.catalog_id()?.0)
}

pub(super) fn restrict<C: Statistics>(
    catalog: &mut C,
    outer: &LogicalOperator<'_>,
    inner: &LogicalOperator<'_>,
    test: &SubqueryTest,
) -> Result<bool, C::Error> {
    use LogicalOperator::*;
    let Join {
        left: base,
        kind: query::JoinKind::Left,
        ..
    } = outer
    else {
        return Ok(false);
    };
    let (Scan { table: a, .. }, Scan { table: b, .. }) = (base.as_ref(), inner) else {
        return Ok(false);
    };
    let SubqueryTest::Quantified {
        left,
        right,
        any: false,
        ..
    } = test
    else {
        return Ok(false);
    };
    let (Some(l), Some(r)) = (column(left), column(right)) else {
        return Ok(false);
    };
    catalog.prepare_access(a, &[])?;
    catalog.prepare_access(b, &[])?;
    Ok(catalog.required_column(a, l)? && catalog.required_column(b, r)?)
}

pub(super) fn projected<C: Statistics>(
    catalog: &mut C,
    inner: &LogicalOperator<'_>,
    test: &SubqueryTest,
) -> Result<Option<Projected>, C::Error> {
    use LogicalOperator::*;
    let SubqueryTest::Quantified {
        operator,
        any: false,
        left,
        right,
    } = test
    else {
        return Ok(None);
    };
    if access::key_comparison(*operator) != Some(query::Comparison::Ne)
        || ![left, right]
            .iter()
            .all(|e| e.sql_type().is_some_and(|t| t.is_signed_integer()))
    {
        return Ok(None);
    }
    let Inline { input, .. } = inner else {
        return Ok(Some(Projected::Hash));
    };
    if let Aggregate {
        input,
        columns,
        sets,
        keys,
        ..
    } = input.as_ref()
    {
        if keys.len() != 1 || !sets.is_empty() || !catalog.hash_aggregation_enabled() {
            return Ok(None);
        }
        let [target] = columns.as_slice() else {
            return Ok(None);
        };
        let (Some(id), Scan { table, .. }) = (column(&target.expression), input.as_ref()) else {
            return Ok(None);
        };
        catalog.prepare_access(table, &[])?;
        return Ok(Some(Projected::Group {
            required: catalog.required_column(table, id)?,
        }));
    }
    if !super::prefer_merge(catalog, inner)? {
        return Ok(Some(Projected::Hash));
    }
    let Project { input, columns, .. } = input.as_ref() else {
        return Ok(Some(Projected::Hash));
    };
    let [target] = columns.as_slice() else {
        return Ok(Some(Projected::Hash));
    };
    let mut node = input.as_ref();
    while let Filter { input, .. } | Join { left: input, .. } = node {
        node = input;
    }
    let required = if let (Scan { table, .. }, Some(column)) = (node, column(&target.expression)) {
        catalog.prepare_access(table, &[])?;
        catalog.required_column(table, column)?
    } else {
        false
    };
    Ok(Some(Projected::Merge {
        preserved_required: required,
    }))
}
