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

//! Conservative eligibility checks for moving predicates between query blocks.

pub(super) use super::super::predicate::{integer, simple_restriction as restriction};
use crate::logical_plan::scope::{Operand, Scope};
use query::Source;

pub(super) fn scan(q: &Scope<'_>) -> bool {
    matches!(q.input.joins.single_root(), Some(Source::Table(i)) if i.0 == 0)
        && matches!(q.input.operands.as_slice(), [Operand::Scan(t)]
            if t.index_hints.is_none() && t.snapshot.is_none() && t.partitions.is_none()
            && t.sampling.is_none() && !t.returning_image)
}

pub(super) fn plain(q: &Scope<'_>) -> bool {
    !q.output.distinct
        && !q.output.row_presence
        && !q.input.straight
        && !q.output.calc_found_rows
        && !q.input.hinted
        && !q.output.has_warnings
        && q.group.is_none()
        && q.having.is_empty()
        && q.order.is_empty()
        && q.limit.is_none()
        && q.input.set.is_none()
        && !q.locks_rows()
        && q.definitions.is_empty()
        && q.output.window_columns.is_empty()
}
