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

//! A strict equality to a projected key rejects a whole nullable
//! dimension. Propagate its fixed value to the other dimension scans,
//! retaining the correlated projection as the source of the probe key.
use super::dimensions::connects;
use crate::logical_plan::scan_at;
use super::{Requirements, projected::split};
use crate::{LogicalOperator, Statistics, access};
use query::{ColumnIdentity, ColumnRef, Comparison, Expr, JoinKind, Predicate, Var};
use sql_types::Oid;

#[derive(Clone)]
pub struct Propagated {
    pub index: Option<(Oid, usize)>,
    pub ids: [u64; 4],
    pub value: i64,
    pub driver_width: usize,
}

fn equality(p: &Predicate, a: usize, b: usize) -> Option<(&Var, &Var)> {
    let Predicate::Compare {
        operator,
        left: Expr::Column(ColumnRef::Column(x)),
        right: Expr::Column(ColumnRef::Column(y)),
        ..
    } = p
    else {
        return None;
    };
    if access::key_comparison(*operator) != Some(Comparison::Eq)
        || ![x, y]
            .iter()
            .all(|v| v.column_type.sql_type.base_type().is_signed_integer())
    {
        return None;
    }
    let (x, y) = if x.relation.0 == a { (x, y) } else { (y, x) };
    (x.relation.0 == a && y.relation.0 == b).then_some((x, y))
}

impl Propagated {
    pub(super) fn choose<C: Statistics>(
        node: &LogicalOperator<'_>,
        spec: &Requirements<'_>,
        catalog: &mut C,
    ) -> Result<Option<Self>, C::Error> {
        let Some((mut plan, source, expr)) = Self::proof(node, spec, catalog) else {
            return Ok(None);
        };
        catalog.prepare_access(source, &[])?;
        plan.index = catalog.parameter_access(source, &expr)?;
        Ok(Some(plan))
    }
    fn proof<'a, 's, C: Statistics>(
        node: &'a LogicalOperator<'s>,
        spec: &Requirements<'_>,
        catalog: &C,
    ) -> Option<(Self, &'a crate::ScanBinding<'s>, Expr)> {
        let [test @ Predicate::Compare { operator, .. }] = spec.filter else {
            return None;
        };
        if !test.is_immutable()
            || !connects(test, &[0, 3])
            || access::key_comparison(*operator).is_none()
        {
            return None;
        }
        let (pair, branch, [link]) = split(node, JoinKind::Inner)? else {
            return None;
        };
        let (a, b, [ab]) = split(pair, JoinKind::Inner)? else {
            return None;
        };
        let (c, child, [cd]) = split(branch, JoinKind::Left)? else {
            return None;
        };
        let (d, derived, [ds]) = split(child, JoinKind::Inner)? else {
            return None;
        };
        if ![a, b, c, d]
            .into_iter()
            .enumerate()
            .all(|(i, n)| scan_at(n, i))
        {
            return None;
        }
        let (fact, dim) = equality(ab, 0, 1)?;
        let (lhs, rhs) = equality(cd, 2, 3)?;
        let (local, output) = equality(ds, 3, 4)?;
        let (key, other) = equality(link, 0, 4)?;
        if fact != key
            || rhs != local
            || output != other
            || !matches!(output.identity,ColumnIdentity::Output(i) if i.0==0)
        {
            return None;
        }
        let LogicalOperator::Inline {
            input,
            lateral: false,
            row_presence: false,
            ..
        } = derived
        else {
            return None;
        };
        let LogicalOperator::Project { columns, input, .. } = &**input else {
            return None;
        };
        let [t] = columns.as_slice() else { return None };
        let Expr::Call {
            function: query::Function::DomainCast(..),
            operands,
            return_type,
            ..
        } = &t.expression
        else {
            return None;
        };
        let [Expr::SignedInteger { value, .. }] = operands.as_ref() else {
            return None;
        };
        if return_type.base_type().builtin() != Some(Oid::INT4) || i32::try_from(*value).is_err() {
            return None;
        }
        let LogicalOperator::Filter { input, predicates } = &**input else {
            return None;
        };
        let (driver, result, []) = split(input, JoinKind::Inner)? else {
            return None;
        };
        let LogicalOperator::Inline {
            input,
            lateral: true,
            ..
        } = result
        else {
            return None;
        };
        let LogicalOperator::Project { input, columns, .. } = &**input else {
            return None;
        };
        if !scan_at(driver, 0)
            || !matches!(&**input, LogicalOperator::OneRow)
            || !predicates.iter().all(Predicate::is_immutable)
            || columns
                .iter()
                .any(|c| c.expression.contains_set_returning_call())
            || !columns.iter().any(|c| c.expression.references_outer())
        {
            return None;
        }
        let LogicalOperator::Scan { table, .. } = driver else {
            return None;
        };
        let LogicalOperator::Scan { table: source, .. } = a else {
            return None;
        };
        Some((
            Self {
                driver_width: catalog.scan_width(table)?,
                index: None,
                ids: [
                    fact.catalog_id()?.0,
                    dim.catalog_id()?.0,
                    lhs.catalog_id()?.0,
                    rhs.catalog_id()?.0,
                ],
                value: *value,
            },
            source,
            Expr::Column(ColumnRef::Column(fact.clone())),
        ))
    }
}
