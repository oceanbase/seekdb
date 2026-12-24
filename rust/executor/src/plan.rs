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

//! Immutable operators and expressions shared with the optimizer.

pub use physical_plan::{
    hash_group_keys, hashable_group_column, write, AggregateCall, AggregateExpr, AnnSearch,
    ExistsStrategy, FulltextSearch, GatherMode, GroupingSet, HeapFetch, IndexEndpoint,
    IndexNestedLoopJoin, IndexProbe, IndexSearch, Inner, InnerReuse, JoinCondition, JoinMethod,
    JoinOutput, KeyArgument, LockPolicy, LockSource, Operator, OrderedSetCall, PhysicalPlan,
    PrimaryKeyOperand, PrimaryKeySelection, PrimaryScan, ProbeKind, ProbeScope, Projection,
    ProjectionItem, RecordKey, RowBound, RowMark, ScalarApplication, ScalarOutput, ScalarProbe,
    ScanAccess, SortKey, SubqueryTest, TextProbe, Transition, TransitionPhase, TupleSearch,
    WindowCondition, WindowConditions, WindowFrame, WindowInput, WindowValue,
};
pub(crate) use physical_plan::{
    scan_slots, simple_predicate, validate_projection_result, BoundSortKey,
};
pub use physical_plan::{
    CaseSelector, ExpressionGroup, FunctionAssertion, FunctionNotice, InputSlot, IntegerMembership,
    PhysicalExpr, PhysicalExprKind, PreparedComparison, PreparedSubjectComparison, SubjectCast,
    WorkspaceLayout,
};
