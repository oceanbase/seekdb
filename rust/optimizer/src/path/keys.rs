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

//! Match connection predicates to the next relation without changing residuals.
use query::{ColumnRef, Comparison, Expr, Predicate, RelationIndex, Var};

pub(crate) fn join_keys(condition: &Predicate, inner: RelationIndex) -> Option<(Vec<Var>, u64)> {
    // Every branch must probe the same attribute. Bound the number of ranges
    // merged per outer row; wider disjunctions keep their normal scan.
    fn collect(condition: &Predicate, inner: RelationIndex, keys: &mut Vec<Var>) -> Option<u64> {
        if let Predicate::Logical {
            operator: query::LogicalOperator::Or,
            operands,
        } = condition
        {
            let mut column = None;
            for operand in operands {
                let Expr::Predicate(branch) = operand else {
                    return None;
                };
                let id = collect(branch, inner, keys)?;
                if column.replace(id).is_some_and(|prior| prior != id) {
                    return None;
                }
            }
            return column;
        }
        if keys.len() >= 16 {
            return None;
        }
        let (outer, id) = join_equality(condition, inner)?;
        keys.push(outer);
        Some(id)
    }
    let mut keys = Vec::new();
    let id = collect(condition, inner, &mut keys)?;
    Some((keys, id))
}

fn join_equality(condition: &Predicate, inner: RelationIndex) -> Option<(Var, u64)> {
    let Predicate::Compare {
        operator,
        left: Expr::Column(ColumnRef::Column(left)),
        right: Expr::Column(ColumnRef::Column(right)),
        ..
    } = condition
    else {
        return None;
    };
    let (outer_key, inner_key) = if left.relation != inner {
        (left, right)
    } else {
        (right, left)
    };
    // PostgreSQL resolves regproc and related identifiers through OID
    // equality. Their physical key is the same integer. Keep the bound
    // predicate as a residual check, as for same-type lookups.
    let oid_key = |var: &Var| {
        use sql_types::Oid;
        matches!(
            var.column_type.sql_type.builtin(),
            Some(Oid::OID | Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGOPERATOR)
        )
    };
    if outer_key.relation.0 >= inner.0
        || inner_key.relation != inner
        || (outer_key.column_type.sql_type != inner_key.column_type.sql_type
            && !(oid_key(outer_key) && oid_key(inner_key)))
    {
        return None;
    }
    let inner_column = inner_key.catalog_id()?;
    // Only the resolved equality operation permits an exact key probe.
    (crate::access::key_comparison(*operator) == Some(Comparison::Eq))
        .then_some((outer_key.clone(), inner_column.0))
}
