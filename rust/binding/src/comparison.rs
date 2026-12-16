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

//! Bind the implementation before rewriting predicates or choosing index access.

use query::{Comparison, ComparisonOperator, Expr};
use crate::BindingCatalog;

/// The operands of USING, quantified predicates and multi-value IN are
/// already bound. Use the same overload selection as scalar predicates.
pub(crate) fn resolve(
    catalog: &impl BindingCatalog,
    operator: Comparison,
    left: &Expr,
    right: &Expr,
) -> error::Result<ComparisonOperator> {
    let Some(builtins) = catalog.builtins().filter(|_| operator != Comparison::NullSafeEq) else {
        return Ok(ComparisonOperator::Native(operator));
    };
    let signature = [left, right].map(|expr| expr.sql_type().map(|ty| ty.oid()));
    let procedure = crate::overload::comparison_routine(builtins, operator, signature)?;
    Ok(ComparisonOperator::Catalog(procedure.into()))
}

pub(crate) fn membership(
    catalog: &impl BindingCatalog,
    negated: bool,
    subject: &Expr,
    values: &[Expr],
) -> error::Result<ComparisonOperator> {
    let operator = if negated { Comparison::Ne } else { Comparison::Eq };
    let first = values.first().ok_or_else(sql_error::unsupported)?;
    resolve(catalog, operator, subject, first)
}

pub(crate) fn bounds(
    catalog: &impl BindingCatalog,
    subject: &Expr,
    lower: &Expr,
    upper: &Expr,
) -> error::Result<[ComparisonOperator; 2]> {
    Ok([
        resolve(catalog, Comparison::Ge, subject, lower)?,
        resolve(catalog, Comparison::Le, subject, upper)?,
    ])
}
