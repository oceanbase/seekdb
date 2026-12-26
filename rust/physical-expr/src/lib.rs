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

//! Physical expression trees and their evaluation for planning and execution.
//! Trees carry immutable input and result locations. Each execution supplies
//! its own context and workspace.

mod assignment;
mod context;
mod control;
mod diagnostic;
mod error;
mod evaluate;
mod expression;
mod filter_constants;
mod json_subscript;
mod overflow;
mod postgres;
mod prepared;
mod program;
pub use prepared::PreparedExpression;
pub mod record;
mod state;
mod subscript;
pub mod traversal;
mod workspace;

pub use assignment::{AssignmentDiagnostic, AssignmentIssue, AssignmentMode, AssignmentSite};
#[cfg(any(test, feature = "test-support"))]
pub use context::with_test_context;
pub use context::{with_standalone_context, EvalContext, Warning};
pub use control::{ExecControl, InterruptPoll};
pub use diagnostic::interruption_diagnostic;
pub use error::Error;
pub use evaluate::{matches_filter, SetRows};
pub use sql_function::SetRow;
pub use expression::{
    CaseSelector, ExpressionGroup, FunctionAssertion, FunctionNotice, InputSlot, IntegerMembership,
    PhysicalExpr, PhysicalExprKind, PreparedComparison, PreparedSubjectComparison, SubjectCast,
    WorkspaceLayout,
};
pub use filter_constants::{bind_filter_constants, startup_test};
pub use overflow::overflow_details;
pub use postgres::{
    assign_array, collect_array, diagnostic_value, input as postgres_input,
    render as postgres_text, text_array, type_output,
};
pub use state::ExpressionState;
pub use workspace::{ExpressionRow, ExpressionWorkspace};

use std::cmp::Ordering;
use values::{NullOrder, ScalarValue, ScalarValueView};

/// Use the same key comparison when sorting and when eliminating adjacent
/// duplicates. The serialized bytes of jsonb do not have its SQL ordering.
pub fn compare_for_ordering(
    left: ScalarValueView<'_>,
    right: ScalarValueView<'_>,
    nulls: NullOrder,
) -> Result<Ordering, Error> {
    if let (Some(a), Some(b)) = (postgres::jsonb_bytes(left), postgres::jsonb_bytes(right)) {
        return json::postgres::compare(
            std::str::from_utf8(a).map_err(|_| Error::InvalidText)?,
            std::str::from_utf8(b).map_err(|_| Error::InvalidText)?,
        )
        .map_err(|_| Error::InvalidText);
    }
    if let (
        ScalarValueView::Text {
            declaration,
            bytes: a,
            ..
        },
        ScalarValueView::Text { bytes: b, .. },
    ) = (left, right)
    {
        if let Some(fields) = declaration.record_fields() {
            return record::field_order(a, b, fields.iter().map(|(_, ty)| ty));
        }
    }
    Ok(left.compare_for_ordering(right, nulls)?)
}

#[cfg(any(test, feature = "test-support"))]
pub fn test_call<T, const N: usize>(oid: sql_types::Oid, arguments: [T; N]) -> PhysicalExprKind<T> {
    use sql_function::{CallDescription, FunctionManager};
    let signature = sql_types::postgres::routines::routine(oid).unwrap();
    let function = FunctionManager::prepare(CallDescription {
        function_oid: oid,
        operator_oid: None,
        variadic_array: false,
        argument_types: signature
            .args
            .iter()
            .map(|argument| argument.sql_type())
            .collect(),
        return_type: signature.result.sql_type(),
        input_collation: None,
        null_behavior: signature.null_behavior,
    })
    .unwrap();
    PhysicalExprKind::Call {
        function: std::sync::Arc::new(function),
        arguments: Box::new(arguments),
        volatility: signature.volatility,
    }
}

#[cfg(test)]
mod tests;
