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

//! Immutable physical expressions, tree rewrites, and result destinations.

use crate::Error;
use charset::TextCollation;
use sql_function::FunctionInfo;
use sql_types::{postgres::{routines::SessionFunction, Comparison, NoticeArgument}, Oid, SqlType};
use std::sync::Arc;
use values::{OverflowPolicy, ScalarValue, Truth};

mod layout;
pub(crate) use layout::ResultTarget;
pub use layout::{ExpressionGroup, WorkspaceLayout};

/// Control forms reuse the selected comparison without reevaluating the subject.
#[derive(Clone, Debug)]
pub enum PreparedComparison {
    UserComparison(Oid),
    Catalog(Arc<FunctionInfo>),
    Native(Comparison, Option<TextCollation>),
}

/// A range bound or CASE arm may need a cast of the original subject.
#[derive(Clone, Debug)]
pub struct SubjectCast {
    pub target: SqlType,
    /// A binary cast still adapts the local value representation.
    pub function: Option<Arc<FunctionInfo>>,
}

#[derive(Clone, Debug)]
pub struct PreparedSubjectComparison {
    pub comparison: PreparedComparison,
    pub cast: Option<Arc<SubjectCast>>,
}

impl From<PreparedComparison> for PreparedSubjectComparison {
    fn from(comparison: PreparedComparison) -> Self {
        Self { comparison, cast: None }
    }
}

#[derive(Clone, Debug)]
pub struct CaseSelector<T> {
    pub input: T,
    pub comparisons: Box<[PreparedSubjectComparison]>,
}

#[derive(Clone, Debug)]
pub struct FunctionAssertion {
    pub condition: Arc<PhysicalExpr>,
    pub message: Option<Arc<PhysicalExpr>>,
}

#[derive(Clone, Debug)]
pub struct FunctionNotice {
    pub parts: Vec<String>,
    pub arguments: Vec<NoticeArgument<(usize, sql_types::Oid)>>,
}

/// Position in the input row of a physical operator.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InputSlot(pub usize);

#[derive(Clone, Debug)]
pub enum PhysicalExprKind<T = Arc<PhysicalExpr>> {
    Input(InputSlot),
    /// A correlated value needed after grouping has replaced the input row.
    OuterInput(InputSlot),
    InvalidAttribute { number: i16, current: Option<Oid> },
    Parameter {
        slot: usize,
    },
    ArrayComparison {
        input: T,
        array: T,
        function: Arc<FunctionInfo>,
        all: bool,
    },
    /// The body has its own input slots and projection scope. Only the
    /// arguments are children in the caller's expression tree.
    SqlCall {
        function: Oid, procedural: bool,
        arguments: Vec<T>, body: Arc<PhysicalExpr>, returns_set: bool,
        strict: bool, assertions: Vec<FunctionAssertion>, notices: Vec<FunctionNotice>,
    },
    SessionCall { function: SessionFunction, arguments: Vec<T>, fields: Box<[(String, sql_types::Oid)]> },
    StatementTimestamp { utc: bool, precision: sql_types::FractionalSecondsPrecision },
    MinMax {
        inputs: Vec<T>,
        greatest: bool,
    },
    Field {
        input: T,
        slot: usize,
        ty: SqlType,
    },
    Array {
        inputs: Vec<T>,
        element: Oid,
    },
    Range { inputs: Vec<T> },
    Record {
        inputs: Vec<T>,
        types: Vec<SqlType>,
    },
    ArrayAccess { array: T, key: T, ty: Oid, membership: bool },
    Subscript { array: T, bounds: Box<[T]>, spec: sql_types::postgres::ArraySubscripts },
    Constant(ScalarValue),
    Call {
        function: Arc<FunctionInfo>,
        arguments: Box<[T]>,
        volatility: sql_types::postgres::routines::Volatility,
    },
    /// Only for comparisons without a pg_operator (e.g. NULL-safe equality).
    NativeCompare(Comparison, Option<TextCollation>, T, T),
    NullIf(PreparedComparison, T, T),
    And(Vec<T>),
    Or(Vec<T>),
    Xor(Vec<T>),
    Not(T),
    Truth(T),
    IsNull(T),
    IsNotNull(T),
    RecordNull { input: T, negated: bool, row_width: Option<usize> },
    IsTruth {
        input: T,
        expected: Truth,
        negated: bool,
    },
    Between {
        operators: [PreparedSubjectComparison; 2],
        input: T,
        lower: T,
        upper: T,
        negated: bool,
    },
    In {
        index: Option<Arc<sql_function::HashedMembership>>,
        /// Build PostgreSQL scalar-array inputs before testing membership.
        evaluate_list: bool,
        operator: PreparedComparison,
        input: T,
        members: Vec<T>,
        /// NOT IN uses <> ALL, IN uses = ANY.
        all: bool,
    },
    FirstNonNull {
        inputs: Vec<T>,
        text_type: Option<TextCollation>,
    },
    /// Literal input, I/O conversion, or an approved binary layout adaptation.
    Convert { input: T },
    BinaryCast { input: T },
    /// COLLATE preserves the source type and typmod, changing only its collation.
    Collate { input: T, target: SqlType },
    Assign { input: T, operation: sql_function::assignment::Assignment, overflow: OverflowPolicy },
    ToBinary(T),
    ConvertCharset {
        input: T,
        target: TextCollation,
    },
    Case {
        selector: Option<CaseSelector<T>>,
        arms: Vec<(T, T)>,
        otherwise: Option<T>,
        text_type: Option<TextCollation>,
    },
}


impl<T> PhysicalExprKind<T> {
    /// Resolves child references from an external expression representation.
    pub fn try_map_children<U, E>(
        self,
        mut map: impl FnMut(T) -> Result<U, E>,
    ) -> Result<PhysicalExprKind<U>, E> {
        self.map_children(&mut map)
    }

    fn map_children<U, E>(
        self,
        mut map: &mut dyn FnMut(T) -> Result<U, E>,
    ) -> Result<PhysicalExprKind<U>, E> {
        Ok(match self {
            Self::Input(value) => PhysicalExprKind::Input(value),
            Self::OuterInput(value) => PhysicalExprKind::OuterInput(value),
            Self::InvalidAttribute { number, current } => PhysicalExprKind::InvalidAttribute { number, current },
            Self::Parameter { slot } => PhysicalExprKind::Parameter { slot },
            Self::ArrayComparison { input, array, function, all } => PhysicalExprKind::ArrayComparison {
                input: map(input)?, array: map(array)?, function, all,
            },
            Self::SqlCall { arguments, body, returns_set, strict, assertions, notices, function, procedural } => PhysicalExprKind::SqlCall {
                function, procedural,
                arguments: arguments.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                body, returns_set, strict, assertions, notices,
            },
            Self::SessionCall { function, arguments, fields } => PhysicalExprKind::SessionCall {
                fields,
                function, arguments: arguments.into_iter().map(&mut map).collect::<Result<_, _>>()?,
            },
            Self::StatementTimestamp { utc, precision } => PhysicalExprKind::StatementTimestamp { utc, precision },
            Self::MinMax { inputs, greatest } => PhysicalExprKind::MinMax {
                inputs: inputs.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                greatest,
            },
            Self::Field { input, slot, ty } => PhysicalExprKind::Field {
                input: map(input)?,
                slot,
                ty,
            },
            Self::Array { inputs, element } => PhysicalExprKind::Array {
                inputs: inputs.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                element,
            },
            Self::Range { inputs } => PhysicalExprKind::Range {
                inputs: inputs.into_iter().map(&mut map).collect::<Result<_, _>>()?,
            },
            Self::Record { inputs, types } => PhysicalExprKind::Record {
                inputs: inputs.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                types,
            },
            Self::Subscript { array, bounds, spec } => PhysicalExprKind::Subscript {
                array: map(array)?, bounds: bounds.into_vec().into_iter().map(&mut map).collect::<Result<_,_>>()?, spec,
            },
            Self::ArrayAccess { array, key, ty, membership } => PhysicalExprKind::ArrayAccess {
                array: map(array)?, key: map(key)?, ty, membership,
            },
            Self::Constant(value) => PhysicalExprKind::Constant(value),
            Self::Call { function, arguments, volatility } => PhysicalExprKind::Call {
                function, volatility, arguments: arguments.into_vec().into_iter().map(&mut map).collect::<Result<_,_>>()?,
            },
            Self::NativeCompare(operation, collation, left, right) =>
                PhysicalExprKind::NativeCompare(operation, collation, map(left)?, map(right)?),
            Self::NullIf(comparison, left, right) => PhysicalExprKind::NullIf(comparison, map(left)?, map(right)?),
            Self::And(value) => PhysicalExprKind::And(value.into_iter().map(&mut map).collect::<Result<_, _>>()?),
            Self::Or(value) => PhysicalExprKind::Or(value.into_iter().map(&mut map).collect::<Result<_, _>>()?),
            Self::Xor(value) => PhysicalExprKind::Xor(value.into_iter().map(&mut map).collect::<Result<_, _>>()?),
            Self::Not(value) => PhysicalExprKind::Not(map(value)?),
            Self::Truth(value) => PhysicalExprKind::Truth(map(value)?),
            Self::IsNull(value) => PhysicalExprKind::IsNull(map(value)?),
            Self::IsNotNull(value) => PhysicalExprKind::IsNotNull(map(value)?),
            Self::RecordNull { input, negated, row_width } => PhysicalExprKind::RecordNull { input: map(input)?, negated, row_width },
            Self::IsTruth { input, expected, negated } => PhysicalExprKind::IsTruth {
                input: map(input)?,
                expected,
                negated,
            },
            Self::Between {
                operators,
                input,
                lower,
                upper,
                negated,
            } => PhysicalExprKind::Between {
                operators,
                input: map(input)?,
                lower: map(lower)?,
                upper: map(upper)?,
                negated,
            },
            Self::In {
                index,
                evaluate_list,
                operator,
                input,
                members,
                all,
            } => PhysicalExprKind::In {
                index,
                evaluate_list,
                operator,
                input: map(input)?,
                members: members.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                all,
            },
            Self::FirstNonNull { inputs, text_type } => PhysicalExprKind::FirstNonNull {
                inputs: inputs.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                text_type,
            },
            Self::BinaryCast { input } => PhysicalExprKind::BinaryCast { input: map(input)? },
            Self::Convert { input } => PhysicalExprKind::Convert { input: map(input)? },
            Self::Collate { input, target } => PhysicalExprKind::Collate { input: map(input)?, target },
            Self::Assign { input, operation, overflow } => PhysicalExprKind::Assign {
                input: map(input)?, operation, overflow,
            },
            Self::ToBinary(value) => PhysicalExprKind::ToBinary(map(value)?),
            Self::ConvertCharset { input, target } => PhysicalExprKind::ConvertCharset { input: map(input)?, target },
            Self::Case { selector, arms, otherwise, text_type } => PhysicalExprKind::Case {
                selector: selector.map(|selector| Ok(CaseSelector { input: map(selector.input)?, comparisons: selector.comparisons })).transpose()?,
                arms: arms.into_iter().map(|(condition, value)| Ok((map(condition)?, map(value)?))).collect::<Result<_, _>>()?,
                otherwise: otherwise.map(&mut map).transpose()?,
                text_type,
            },
        })
    }

    pub(crate) fn visit_children(&self, mut visit: impl FnMut(&T)) {
        match self {
            Self::Input(_) | Self::OuterInput(_)
            | Self::InvalidAttribute { .. }
            | Self::Parameter { .. }
            | Self::StatementTimestamp { .. }
            | Self::Constant(_) => {}
            Self::Call { arguments, .. } => arguments.iter().for_each(&mut visit),
            Self::Subscript { array, bounds, .. } => {
                visit(array);
                for value in bounds { visit(value); }
            }
            Self::ArrayComparison { input: left, array: right, .. }
            | Self::ArrayAccess { array: left, key: right, .. }
            | Self::NativeCompare(_, _, left, right) | Self::NullIf(_, left, right) => {
                visit(left);
                visit(right);
            }
            Self::SqlCall { arguments: value, .. }
            | Self::SessionCall { arguments: value, .. }
            | Self::And(value)
            | Self::Or(value)
            | Self::Xor(value) => {
                value.iter().for_each(&mut visit);
            }
            Self::Not(value)
            | Self::Truth(value)
            | Self::IsNull(value)
            | Self::IsNotNull(value)
            | Self::ToBinary(value) => {
                visit(value);
            }
            Self::IsTruth { input, .. }
            | Self::RecordNull { input, .. }
            | Self::Field { input, .. }
            | Self::BinaryCast { input }
            | Self::Convert { input }
            | Self::Collate { input, .. }
            | Self::Assign { input, .. }
            | Self::ConvertCharset { input, .. } => {
                visit(input);
            }
            Self::Between { input, lower, upper, .. } => {
                visit(input);
                visit(lower);
                visit(upper);
            }
            Self::In { input, members, .. } => {
                visit(input);
                members.iter().for_each(&mut visit);
            }
            Self::MinMax { inputs, .. }
            | Self::Array { inputs, .. }
            | Self::Range { inputs }
            | Self::Record { inputs, .. }
            | Self::FirstNonNull { inputs, .. }
            => inputs.iter().for_each(&mut visit),
            Self::Case { selector, arms, otherwise, .. } => {
                if let Some(selector) = selector {
                    visit(&selector.input);
                }
                for (condition, value) in arms {
                    visit(condition);
                    visit(value);
                }
                otherwise.iter().for_each(&mut visit);
            }
        }
    }

    pub fn assignment(input: T, target: &SqlType, overflow: OverflowPolicy) -> Option<Self> {
        Some(Self::Assign {
            input,
            operation: sql_function::assignment::Assignment::bind(target)?,
            overflow,
        })
    }

    pub fn column_assignment(input: T, target: &SqlType) -> Self {
        use sql_function::assignment::{Assignment, Column};
        Self::Assign {
            input,
            operation: Assignment::Column(Column::bind(target)),
            overflow: OverflowPolicy::Error,
        }
    }
}

pub(crate) const MAX_DEPTH: usize = 64;
pub(super) const MAX_EVALUATION_NODES: usize = 65_536;

/// An immutable executable expression. Each child is independently owned.
#[derive(Clone, Debug)]
pub struct PhysicalExpr {
    compiled: crate::program::Compiled,
    kind: PhysicalExprKind,
    result_type: SqlType,
    projection_slot: Option<usize>,
    target: ResultTarget,
    depth: usize,
    size: usize,
}

impl PhysicalExpr {
    /// Consume a node for rewriting. Rebuild derived depth and size after
    /// mapping its children, and leave shared plans unchanged.
    pub fn into_parts(self: Arc<Self>) -> (PhysicalExprKind, SqlType) {
        let node = Arc::unwrap_or_clone(self);
        (node.kind, node.result_type)
    }

    /// The memo slot does not affect the validated tree shape.
    pub fn with_memo_slot(mut self: Arc<Self>, slot: usize) -> Arc<Self> {
        let node = Arc::make_mut(&mut self);
        node.compiled = Default::default();
        node.projection_slot = Some(slot);
        self
    }

    pub fn try_map_children<E>(
        &self,
        mut map: impl FnMut(Arc<Self>) -> Result<Arc<Self>, E>,
    ) -> Result<PhysicalExprKind, E> {
        self.kind.clone().map_children(&mut map)
    }

    pub fn try_new(kind: PhysicalExprKind, result_type: SqlType) -> Result<Arc<Self>, Error> {
        Self::with_projection_slot(kind, result_type, None)
    }

    pub fn with_projection_slot(
        kind: PhysicalExprKind,
        result_type: SqlType,
        projection_slot: Option<usize>,
    ) -> Result<Arc<Self>, Error> {
        if matches!(&kind, PhysicalExprKind::MinMax { inputs, .. } if inputs.is_empty()) {
            return Err(Error::InvalidProgram);
        }
        let mut depth = 1;
        let mut size = 1usize;
        kind.visit_children(|child| {
            depth = depth.max(child.depth + 1);
            size = size.saturating_add(child.size);
        });
        if let PhysicalExprKind::SqlCall { body, .. } = &kind {
            depth = depth.max(body.depth + 1);
            size = size.saturating_add(body.size);
        }
        if depth > MAX_DEPTH || size > MAX_EVALUATION_NODES {
            return Err(Error::ProgramLimit);
        }
        Ok(Arc::new(Self { compiled: Default::default(), kind, result_type, projection_slot, target: ResultTarget::Value, depth, size }))
    }

    pub fn input(slot: InputSlot, result_type: SqlType) -> Arc<Self> {
        Arc::new(Self { compiled: Default::default(), kind: PhysicalExprKind::Input(slot), result_type, projection_slot: None, target: ResultTarget::Value, depth: 1, size: 1 })
    }

    pub fn constant(value: ScalarValue, result_type: SqlType) -> Arc<Self> {
        Arc::new(Self { compiled: Default::default(), kind: PhysicalExprKind::Constant(value), result_type, projection_slot: None, target: ResultTarget::Value, depth: 1, size: 1 })
    }

    pub fn result_type(&self) -> &SqlType {
        &self.result_type
    }

    /// Resolve the immutable program before charging a retained plan.
    /// This does not read input values or invoke SQL functions.
    pub fn prepare_program(&self) {
        self.program();
    }

    pub(super) fn program(&self) -> &Arc<crate::program::Program> {
        self.compiled.get(self)
    }

    /// Charge the tree and retained literal buffers to its cache entry.
    /// Shared subtrees are conservatively counted at each reference.
    pub fn retained_bytes(&self) -> usize {
        self.retained_bytes_if(&mut |_| true)
    }

    /// A plan can share subtrees across expressions. Skip a subtree when
    /// the owner has already accounted for it through another reference.
    pub fn retained_bytes_if(&self, include: &mut impl FnMut(&Self) -> bool) -> usize {
        if !include(self) { return 0; }
        let mut bytes = size_of::<Self>() + 2 * size_of::<usize>()
            + self.compiled.retained_bytes() + self.target.retained_bytes();
        if let PhysicalExprKind::Constant(value) = &self.kind {
            bytes += value.retained_payload_bytes();
        }
        if let PhysicalExprKind::In { index: Some(index), .. } = &self.kind {
            bytes += index.retained_bytes();
        }
        if let PhysicalExprKind::SqlCall { body, assertions, notices, .. } = &self.kind {
            bytes += assertions.capacity() * size_of::<FunctionAssertion>();
            for check in assertions {
                bytes += check.condition.retained_bytes_if(include);
                bytes += check.message.as_ref().map_or(0, |msg| msg.retained_bytes_if(include));
            }
            bytes += body.retained_bytes_if(include) + notices.capacity() * size_of::<FunctionNotice>();
            for n in notices {
                bytes += n.parts.capacity() * size_of::<String>() + n.parts.iter().map(String::capacity).sum::<usize>();
                bytes += n.arguments.capacity() * size_of::<NoticeArgument<(usize, sql_types::Oid)>>();
                for argument in &n.arguments {
                    match argument {
                        NoticeArgument::Setting(key) => bytes += key.capacity(),
                        NoticeArgument::RowJson { fields, .. } => {
                            bytes += fields.capacity() * size_of::<(String, Oid)>()
                                + fields.iter().map(|(name, _)| name.capacity()).sum::<usize>();
                        }
                        NoticeArgument::Input(_) => {}
                    }
                }
            }
        }
        self.kind.visit_children(|child| bytes += size_of::<Arc<Self>>() + child.retained_bytes_if(include));
        bytes
    }

    /// Inspect one expression scope, stopping at the first rejected node.
    /// A called SQL function's body has its own independent input contract.
    pub fn all_nodes(&self, accepts: &impl Fn(&Self) -> bool) -> bool {
        if !accepts(self) {
            return false;
        }
        let mut valid = true;
        self.kind.visit_children(|child| {
            valid = valid && child.all_nodes(accepts);
        });
        valid
    }

    pub fn visit_inputs(&self, visit: &mut impl FnMut(InputSlot)) {
        if let Some(slot) = self.input_slot() { visit(slot); }
        self.kind.visit_children(|child| child.visit_inputs(visit));
    }

    /// Input domains survive even when a producer has folded a literal
    /// into an untyped projection payload.
    pub fn visit_input_types(&self, visit: &mut impl FnMut(InputSlot, &SqlType)) {
        if let Some(slot) = self.input_slot() { visit(slot, self.result_type()); }
        self.kind.visit_children(|child| child.visit_input_types(visit));
    }

    /// Position in the per-row projection memo, if shared by several expressions.
    pub fn projection_slot(&self) -> Option<usize> {
        self.projection_slot
    }

    pub(crate) fn target(&self) -> &ResultTarget {
        &self.target
    }

    pub fn input_slot(&self) -> Option<InputSlot> {
        match self.kind {
            PhysicalExprKind::Input(slot) => Some(slot),
            _ => None,
        }
    }

    pub fn kind(&self) -> &PhysicalExprKind {
        &self.kind
    }

    pub fn contains_set(&self) -> bool {
        self.returns_set() || self.has_set_argument()
    }

    pub fn has_set_argument(&self) -> bool {
        let mut found = false;
        self.kind.visit_children(|child| found = found || child.contains_set());
        found
    }

    pub fn returns_set(&self) -> bool {
        match self.kind() {
            PhysicalExprKind::SessionCall { function, .. } => function.returns_set(),
            PhysicalExprKind::Call { function, .. } => function.row_function().is_some_and(|f| f.returns_set()),
            _ => false,
        }
    }
}
