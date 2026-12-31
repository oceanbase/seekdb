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

mod context;
mod control;
mod diagnostic;
mod error;
mod evaluate;
mod expression;
mod filter_constants;
mod json_subscript;
mod ordering;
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

pub use sql_function::assignment::{AssignmentDiagnostic, AssignmentIssue, AssignmentMode, AssignmentSite};
pub use context::{with_standalone_context, EvalContext, Warning};
pub use control::{ExecControl, InterruptPoll};
pub use diagnostic::{assignment_diagnostic, interruption_diagnostic};
pub use error::Error;
pub use evaluate::matches_filter;
pub use sql_function::{SetRow, SetRows};
pub use expression::{
    CaseSelector, ExpressionGroup, FunctionAssertion, FunctionNotice, InputSlot,
    PhysicalExpr, PhysicalExprKind, PreparedComparison, PreparedSubjectComparison, SubjectCast,
    WorkspaceLayout,
};
pub use filter_constants::{bind_filter_constants, startup_test};
pub use overflow::overflow_details;
pub use postgres::{
    array_element, array_item_text, assign_array, collect_array, diagnostic_value, input as postgres_input,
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
    Ok(sql_function::compare_for_ordering(left, right, nulls)?)
}
