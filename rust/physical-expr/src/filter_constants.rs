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

//! Specialize immutable input conversions once for a scan, including empty scans.

use super::{Error, EvalContext, ExpressionGroup, PhysicalExpr, PhysicalExprKind as Kind, ScalarValue};
use values::Truth;
use sql_types::postgres::{
    Oid,
    routines::Volatility,
};
use std::{borrow::Cow, sync::Arc};

fn constant(expr: &PhysicalExpr, generic: bool) -> bool {
    match expr.kind() {
        Kind::Constant(_) => true,
        Kind::Parameter { .. } => !generic,
        Kind::Collate { input, .. } => constant(input, generic),
        Kind::Convert { input } if expr.result_type().oid() == Oid::TEXT
            && matches!(input.result_type().oid(), Oid::UNKNOWN | Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR) =>
            constant(input, generic),
        Kind::Call { function, arguments, volatility: Volatility::Immutable, .. } =>
            function.row_function().is_none() && arguments.iter().all(|arg| constant(arg, generic)),
        _ => false,
    }
}

impl PhysicalExpr {
    /// A closed immutable call can be evaluated without a row or a session.
    /// Keep errors in the original expression so a dead arm stays unevaluated.
    pub fn plan_literal(&self) -> Option<ScalarValue> {
        if constant(self, true) || input_cast(self, true) {
            crate::with_standalone_context(|context| crate::ColumnEvaluation::values(&[], &[], context).value(self)).ok()
        } else {
            None
        }
    }
}

fn input_cast(expr: &PhysicalExpr, generic: bool) -> bool {
    let Kind::Convert { input } = expr.kind() else { return false };
    let result = expr.result_type();
    // Timezone, catalog and session dependent casts stay in the execution path.
    let Some(target) = result.builtin() else {
        return false;
    };
    matches!(
        target.array_element().unwrap_or(target),
        Oid::BOOL
            | Oid::INT2
            | Oid::INT4
            | Oid::INT8
            | Oid::FLOAT4
            | Oid::FLOAT8
            | Oid::NUMERIC
            | Oid::UUID
            | Oid::BYTEA
            | Oid::INET
            | Oid::CIDR
            | Oid::PG_SNAPSHOT | Oid::TXID_SNAPSHOT
            | Oid::XID8 | Oid::OID8
            | Oid::TID
            | Oid::OID
    ) && constant(input, generic)
}

fn candidate(expr: &PhysicalExpr, generic: bool) -> bool {
    // Do not enter conditional branches or function bodies with their own scope.
    if matches!(
        expr.kind(),
        Kind::Case { .. } | Kind::FirstNonNull { .. } | Kind::SqlCall { .. }
    ) {
        return false;
    }
    let mut found = input_cast(expr, generic);
    expr.kind()
        .visit_children(|child| found = found || candidate(child, generic));
    found
}

fn literal_truth(expr: &PhysicalExpr) -> Option<Truth> {
    match expr.kind() {
        Kind::Constant(v) => v.truth().ok(),
        Kind::Truth(input) => literal_truth(input),
        _ => None,
    }
}

fn specialize(
    expr: &Arc<PhysicalExpr>,
    params: &[ScalarValue],
    eval: EvalContext<'_>,
) -> Result<Arc<PhysicalExpr>, Error> {
    if input_cast(expr, eval.generic_plan) {
        let value = crate::ColumnEvaluation::values(&[], params, eval).value(expr)?;
        return Ok(PhysicalExpr::constant(value, expr.result_type().clone()));
    }
    let stop = match expr.kind() {
        Kind::And(_) => Some(Truth::False),
        Kind::Or(_) => Some(Truth::True),
        _ => None,
    };
    let mut done = false;
    let kind = expr.try_map_children(|child| {
        let child = if !done && candidate(&child, eval.generic_plan) {
            specialize(&child, params, eval)?
        } else {
            child
        };
        done |= stop.is_some() && literal_truth(&child) == stop;
        Ok::<_, Error>(child)
    })?;
    PhysicalExpr::try_new(kind, expr.result_type().clone())
}

/// Keep the prepared expression tree immutable. Ordinary filters borrow it
/// without allocating, and each execution owns only its specialized branches.
pub fn bind_filter_constants<'a>(
    filters: &'a [Arc<PhysicalExpr>],
    params: &[ScalarValue],
    eval: EvalContext<'_>,
) -> Result<Cow<'a, [Arc<PhysicalExpr>]>, Error> {
    let mut bound = Cow::Borrowed(filters);
    for (i, expr) in filters.iter().enumerate() {
        if candidate(expr, eval.generic_plan) {
            bound.to_mut()[i] = specialize(expr, params, eval)?;
        }
        if literal_truth(&bound[i]) == Some(Truth::False) {
            break;
        }
    }
    Ok(bound)
}

impl ExpressionGroup {
    /// A startup test can consume a prefix before scan constants are evaluated.
    /// Keep the prepared destinations when the entire predicate list is unchanged.
    pub fn bind_constants(
        &self,
        skip: usize,
        params: &[ScalarValue],
        eval: EvalContext<'_>,
    ) -> Result<Cow<'_, Self>, Error> {
        let remaining = self.get(skip..).ok_or(Error::InvalidProgram)?;
        match bind_filter_constants(remaining, params, eval)? {
            Cow::Borrowed(_) if skip == 0 => Ok(Cow::Borrowed(self)),
            expressions => Ok(Cow::Owned(Self::predicates(expressions.into_owned()))),
        }
    }
}

/// A comparison between execution constants can gate an entire input.
/// Keep variable, volatile and scope-dependent expressions per row.
pub fn startup_test(test: &PhysicalExpr) -> bool {
    let fixed = |e: &PhysicalExpr| matches!(e.kind(),
        Kind::Constant(_) | Kind::StatementTimestamp { .. } | Kind::Parameter { .. }
        | Kind::OuterInput(_));
    match test.kind() {
        Kind::IsNull(e) | Kind::IsNotNull(e) => matches!(e.kind(),
            Kind::Call { function, arguments, volatility: Volatility::Stable, .. }
                if arguments.is_empty() && function.row_function().is_none()),
        Kind::NativeCompare(_, _, a, b) => fixed(a) && fixed(b),
        Kind::Call { arguments, function, volatility: Volatility::Immutable, .. } =>
            function.row_function().is_none() && arguments.len() == 2
                && function.is_comparison() && arguments.iter().all(|v| fixed(v)),
        _ => false,
    }
}
