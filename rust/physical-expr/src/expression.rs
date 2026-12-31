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
use sql_types::{postgres::{routines::SessionFunction, Comparison, NoticeArgument}, IntegerWidth, Oid, SqlType};
use std::sync::Arc;
use values::{OverflowPolicy, ScalarValue, Truth};

mod layout;
pub(crate) use layout::ResultTarget;
pub use layout::{ExpressionGroup, WorkspaceLayout};

/// Original member offsets allow collision checks with the selected SQL
/// equality and retain the original expression for plan display.
#[derive(Debug)]
pub struct IntegerMembership {
    pub(crate) equality: Oid,
    pub(crate) buckets: std::collections::HashMap<i32, Vec<usize>>,
    pub(crate) null: Option<usize>,
}

impl IntegerMembership {
    pub fn prepare(equality: Oid, members: &[Arc<PhysicalExpr>]) -> Option<Arc<Self>> {
        let mut index = Self { equality, buckets: Default::default(), null: None };
        for (i, member) in members.iter().enumerate() {
            match crate::with_standalone_context(|context| crate::ColumnEvaluation::values(&[], &[], context).value(member)).ok()?.as_i64().ok()? {
                None => index.null = Some(i),
                Some(word) => {
                    let hash = sql_types::postgres::hash_int4(i32::try_from(word).ok()?);
                    index.buckets.entry(hash).or_default().push(i);
                }
            }
        }
        Some(Arc::new(index))
    }
}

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
    Like {
        input: T,
        pattern: T,
        escape: T,
        insensitive: bool,
        binary: bool,
        collation: Option<Oid>,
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
        function: Oid, plpgsql: bool,
        arguments: Vec<T>, body: Arc<PhysicalExpr>, returns_set: bool,
        strict: bool, assertions: Vec<FunctionAssertion>, notices: Vec<FunctionNotice>,
    },
    SessionCall { function: SessionFunction, arguments: Vec<T>, fields: Box<[(String, sql_types::Oid)]> },
    StatementTimestamp { utc: bool, precision: sql_types::FractionalSecondsPrecision },
    MinMax {
        inputs: Vec<T>,
        greatest: bool,
        collation: Option<TextCollation>,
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
        index: Option<Arc<IntegerMembership>>,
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
    AssignFloating {
        input: T,
        target: SqlType,
        overflow: OverflowPolicy,
    },
    AssignCharacter {
        input: T,
        target: SqlType,
        overflow: OverflowPolicy,
    },
    AssignText {
        input: T,
        target: SqlType,
        overflow: OverflowPolicy,
    },
    AssignBinary {
        input: T,
        max_bytes: u32,
        overflow: OverflowPolicy,
    },
    ToBinary(T),
    ConvertCharset {
        input: T,
        target: TextCollation,
    },
    CastInteger {
        input: T,
        target: IntegerWidth,
        overflow: OverflowPolicy,
    },
    AssignSqlValue { input: T, target: SqlType },
    AssignDecimal {
        input: T,
        target: SqlType,
        overflow: OverflowPolicy,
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
            Self::Like { input, pattern, escape, binary, collation, insensitive } => PhysicalExprKind::Like {
                input: map(input)?, pattern: map(pattern)?, escape: map(escape)?, binary, collation, insensitive,
            },
            Self::ArrayComparison { input, array, function, all } => PhysicalExprKind::ArrayComparison {
                input: map(input)?, array: map(array)?, function, all,
            },
            Self::SqlCall { arguments, body, returns_set, strict, assertions, notices, function, plpgsql } => PhysicalExprKind::SqlCall {
                function, plpgsql,
                arguments: arguments.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                body, returns_set, strict, assertions, notices,
            },
            Self::SessionCall { function, arguments, fields } => PhysicalExprKind::SessionCall {
                fields,
                function, arguments: arguments.into_iter().map(&mut map).collect::<Result<_, _>>()?,
            },
            Self::StatementTimestamp { utc, precision } => PhysicalExprKind::StatementTimestamp { utc, precision },
            Self::MinMax { inputs, greatest, collation } => PhysicalExprKind::MinMax {
                inputs: inputs.into_iter().map(&mut map).collect::<Result<_, _>>()?,
                greatest,
                collation,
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
            Self::AssignFloating { input, target, overflow } => PhysicalExprKind::AssignFloating {
                input: map(input)?,
                target,
                overflow,
            },
            Self::AssignCharacter { input, target, overflow } => PhysicalExprKind::AssignCharacter {
                input: map(input)?,
                target,
                overflow,
            },
            Self::AssignText { input, target, overflow } => PhysicalExprKind::AssignText {
                input: map(input)?,
                target,
                overflow,
            },
            Self::AssignBinary { input, max_bytes, overflow } => PhysicalExprKind::AssignBinary {
                input: map(input)?,
                max_bytes,
                overflow,
            },
            Self::ToBinary(value) => PhysicalExprKind::ToBinary(map(value)?),
            Self::ConvertCharset { input, target } => PhysicalExprKind::ConvertCharset { input: map(input)?, target },
            Self::CastInteger { input, target, overflow } => PhysicalExprKind::CastInteger {
                input: map(input)?,
                target,
                overflow,
            },
            Self::AssignSqlValue { input, target } => PhysicalExprKind::AssignSqlValue {
                input: map(input)?, target,
            },
            Self::AssignDecimal { input, target, overflow } => PhysicalExprKind::AssignDecimal {
                input: map(input)?,
                target,
                overflow,
            },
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
            Self::Like { input, pattern, escape, .. } => {
                visit(input);
                visit(pattern);
                visit(escape);
            }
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
            | Self::AssignFloating { input, .. }
            | Self::AssignCharacter { input, .. }
            | Self::AssignText { input, .. }
            | Self::AssignBinary { input, .. }
            | Self::ConvertCharset { input, .. }
            | Self::CastInteger { input, .. }
            | Self::AssignSqlValue { input, .. }
            | Self::AssignDecimal { input, .. } => {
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
        Some(match target.oid() {
            Oid::INT2 | Oid::INT4 | Oid::INT8 => Self::CastInteger {
                input,
                target: target.integer_width()?,
                overflow,
            },
            Oid::NUMERIC => {
                Self::AssignDecimal {
                    input,
                    target: target.clone(),
                    overflow,
                }
            }
            Oid::FLOAT4 | Oid::FLOAT8 => Self::AssignFloating {
                input,
                target: target.clone(),
                overflow,
            },
            Oid::BPCHAR | Oid::VARCHAR if target.max_chars().is_some() => Self::AssignCharacter {
                input,
                target: target.clone(),
                overflow,
            },
            Oid::TEXT if target.is_text_lob() => Self::AssignText {
                input,
                target: target.clone(),
                overflow,
            },
            Oid::BYTEA if let Some(max_bytes) = target.max_bytes() => Self::AssignBinary {
                input,
                max_bytes,
                overflow,
            },
            Oid::BOOL | Oid::OID | Oid::REGPROC | Oid::REGTYPE | Oid::BYTEA => {
                Self::AssignSqlValue {
                    input,
                    target: target.clone(),
                }
            }
            _ if target.is_text() => Self::AssignSqlValue {
                input,
                target: target.clone(),
            },
            _ => return None,
        })
    }
}

pub(crate) const MAX_DEPTH: usize = 64;
const MAX_EVALUATION_NODES: usize = 65_536;

/// An immutable executable expression. Each child is independently owned.
#[derive(Clone, Debug)]
pub struct PhysicalExpr {
    kind: PhysicalExprKind,
    result_type: SqlType,
    projection_slot: Option<usize>,
    target: ResultTarget,
    // A fixed-width consumer can finish one position at a time without
    // retaining a column of potentially large intermediate values.
    pub(super) expanding_operand: bool,
    pub(super) guest: bool,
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
        Arc::make_mut(&mut self).projection_slot = Some(slot);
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
        let mut depth = 1;
        let mut size = 1usize;
        let mut guest = matches!(&kind, PhysicalExprKind::SessionCall { function: SessionFunction::Wasm { .. }, .. });
        let mut expanding_operand = false;
        kind.visit_children(|child| {
            guest |= child.guest;
            expanding_operand |= child.expanding_operand || child.produces_payload();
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
        Ok(Arc::new(Self { kind, result_type, projection_slot, target: ResultTarget::Value, expanding_operand, guest, depth, size }))
    }

    pub fn input(slot: InputSlot, result_type: SqlType) -> Arc<Self> {
        Arc::new(Self { kind: PhysicalExprKind::Input(slot), result_type, projection_slot: None, target: ResultTarget::Value, expanding_operand: false, guest: false, depth: 1, size: 1 })
    }

    pub fn constant(value: ScalarValue, result_type: SqlType) -> Arc<Self> {
        Arc::new(Self { kind: PhysicalExprKind::Constant(value), result_type, projection_slot: None, target: ResultTarget::Value, expanding_operand: false, guest: false, depth: 1, size: 1 })
    }

    pub fn calls_wasm(&self) -> bool {
        self.guest
    }

    pub fn has_expanding_operand(&self) -> bool {
        self.expanding_operand
    }

    /// The binder represents an ordinary string literal as VARCHAR. An
    /// unbounded TEXT cast with the same encoding can keep its allocation.
    pub(super) fn borrows_text_literal(&self) -> bool {
        let PhysicalExprKind::Convert { input } = self.kind() else { return false };
        matches!(input.kind(), PhysicalExprKind::Constant(_))
            && matches!(input.result_type().builtin(), Some(Oid::TEXT | Oid::VARCHAR))
            && self.result_type.builtin() == Some(Oid::TEXT)
            && self.result_type.text_collation() == input.result_type().text_collation()
    }

    pub fn produces_payload(&self) -> bool {
        use PhysicalExprKind::*;
        if matches!(self.kind(), Input(_) | OuterInput(_) | Parameter { .. } | Constant(_))
            || self.borrows_text_literal()
        {
            return false;
        }
        let base = self.result_type.base_type();
        !base.is_integer() && !base.is_floating() && !base.is_named_enum()
            && !base.is_null() && base.oid() != Oid::BOOL
    }

    pub fn result_type(&self) -> &SqlType {
        &self.result_type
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
        let mut bytes = size_of::<Self>() + 2 * size_of::<usize>();
        if let PhysicalExprKind::Constant(value) = &self.kind {
            bytes += value.retained_payload_bytes();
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

    pub fn projection_slot(&self) -> Option<usize> {
        self.projection_slot
    }

    pub(crate) fn target(&self) -> ResultTarget {
        self.target
    }

    /// A strict built-in comparison of two signed integer slots can be
    /// evaluated before constructing a joined tuple. Keep casts, user
    /// operators and null-safe equality on the expression evaluator.
    pub fn integer_slot_comparison(
        &self,
    ) -> Option<(Comparison, InputSlot, InputSlot)> {
        let (comparison, left, right) = self.integer_operands()?;
        Some((comparison, left.input_slot()?, right.input_slot()?))
    }

    pub(crate) fn integer_operands(&self) -> Option<(Comparison, &Self, &Self)> {
        use sql_types::postgres::routines::Volatility;
        let (comparison, left, right) = match self.kind() {
            PhysicalExprKind::NativeCompare(op, _, left, right) => (*op, left, right),
            PhysicalExprKind::Call { function, arguments, volatility: Volatility::Immutable, .. }
                if function.is_strict() => {
                    let [left, right] = arguments.as_ref() else { return None };
                    (function.comparison()?, left, right)
                }
            _ => return None,
        };
        let integer = |e: &PhysicalExpr| matches!(e.result_type().builtin(), Some(Oid::INT2 | Oid::INT4 | Oid::INT8));
        if comparison == Comparison::NullSafeEq || !integer(left) || !integer(right) {
            return None;
        }
        left.input_slot()?;
        right.input_slot()?;
        Some((comparison, left, right))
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
