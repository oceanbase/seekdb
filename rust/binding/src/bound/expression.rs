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

use std::borrow::Cow;

use ::types::cast::{CastSyntax, CastTarget};
use ::types::expression::{
    JsonDocumentFunction, NumericFunction, StringEditFunction, StringIntegerFunction,
    StringLengthKind, TrimFunction,
};
use ::types::query::{FrameBound, FrameIntervalUnit, FrameUnit, FulltextMode};
use ::types::LogicalTypeId;
use ::types::{CollationCoercibility, LogicalType};
use charset::TextCollation;

use super::{BoundLiteral, ColumnRef, BoundColumnRef};

#[derive(Clone, PartialEq)]
pub enum BoundExpr {
    Null,
    Literal(Box<BoundLiteral>),
    TemporalLiteral(BoundTemporalLiteral),
    StatementTimestamp {
        utc: bool,
        return_type: LogicalType,
    },
    FromUnixTime {
        seconds: Box<Self>,
        return_type: LogicalType,
    },
    UnixTimestamp {
        local: Option<Box<Self>>,
        return_type: LogicalType,
    },
    DateUnit(Vec<u8>),
    UserVariable(Vec<u8>),
    Boolean(bool),
    Parameter(BoundParameter),
    Column(BoundColumnRef),
    DefaultColumn(Box<BoundExpr>),
    InsertedValue(ColumnRef),
    InsertSelectColumn {
        index: usize,
        return_type: Option<LogicalType>,
        nullable: bool,
        display_width: catalog_metadata::ColumnWidth,
        inserted_value: bool,
    },
    OuterColumn {
        levels: usize,
        value: BoundColumnRef,
    },
    OuterOutput {
        levels: usize,
        index: super::OutputOrdinal,
        return_type: Option<LogicalType>,
        nullable: bool,
        display_width: catalog_metadata::ColumnWidth,
    },
    Subquery {
        index: usize,
        width: usize,
        return_type: Option<LogicalType>,
        nullable: bool,
        display_width: catalog_metadata::ColumnWidth,
        set: bool,
    },
    Quantified {
        query: Box<BoundExpr>,
        any: bool,
    },
    SignedInteger {
        value: i64,
        length: i16,
        precision: i16,
    },
    UnsignedInteger {
        value: u64,
        length: i16,
        precision: i16,
    },
    Arithmetic(Box<Arithmetic>),
    Negate(Box<BoundExpr>),
    Numeric {
        function: NumericFunction,
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        return_type: Option<LogicalType>,
        nullable: bool,
        precision: i16,
    },
    Round {
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        return_type: Option<LogicalType>,
        nullable: bool,
        precision: i16,
    },
    Truncate {
        operands: Box<[BoundExpr]>,
        return_type: Option<LogicalType>,
        nullable: bool,
        precision: i16,
    },
    Power {
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        return_type: Option<LogicalType>,
        nullable: bool,
        precision: i16,
    },
    Logarithm {
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        return_type: Option<LogicalType>,
        nullable: bool,
        precision: i16,
    },
    StringEdit {
        function: StringEditFunction,
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        return_type: Option<LogicalType>,
        nullable: bool,
        length: i32,
    },
    Trim {
        function: TrimFunction,
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        return_type: Option<LogicalType>,
        nullable: bool,
        length: i32,
    },
    StringLength {
        kind: StringLengthKind,
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        return_type: Option<LogicalType>,
        nullable: bool,
        precision: i16,
    },
    StringInteger {
        function: StringIntegerFunction,
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        return_type: Option<LogicalType>,
        nullable: bool,
        precision: i16,
    },
    JsonDocument {
        function: JsonDocumentFunction,
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        output: CastOutput,
    },
    CaseConversion {
        uppercase: bool,
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        return_type: Option<LogicalType>,
        nullable: bool,
        length: i32,
    },
    Concat {
        syntax: ConcatSyntax<Box<[u8]>>,
        operands: Box<[BoundExpr]>,
        return_type: Option<LogicalType>,
        nullable: bool,
        length: i32,
    },
    IfNull {
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        return_type: Option<LogicalType>,
        nullable: bool,
        display_width: catalog_metadata::ColumnWidth,
    },
    Coalesce {
        operands: Box<[BoundExpr]>,
        return_type: Option<LogicalType>,
        nullable: bool,
        display_width: catalog_metadata::ColumnWidth,
    },
    NullIf {
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        return_type: Option<LogicalType>,
        nullable: bool,
        display_width: catalog_metadata::ColumnWidth,
    },
    MatchAgainst {
        mode: FulltextMode,
        columns: Box<[BoundColumnRef]>,
        search: Box<BoundExpr>,
    },
    ElasticMatch {
        columns: Box<[(BoundColumnRef, BoundExpr)]>,
        search: Box<BoundExpr>,
        options: Box<BoundExpr>,
    },
    MatchScore,
    Bitwise {
        operator: BitwiseOperator,
        operands: Box<[BoundExpr]>,
        return_type: Option<LogicalType>,
        nullable: bool,
    },
    Cast {
        value: Box<BoundExpr>,
        output: CastOutput,
    },
    Collate {
        value: Box<BoundExpr>,
        target: CollationTarget,
    },
    Case(Box<BoundCase>),
    Aggregate(Box<Aggregate>),
    Window(Box<Window>),
    Predicate(Box<BoundPredicate>),
    Row(Vec<BoundExpr>),
    OutputColumn {
        index: super::OutputOrdinal,
        return_type: Option<LogicalType>,
        nullable: bool,
        display_width: catalog_metadata::ColumnWidth,
    },
}

#[derive(Clone, Copy, PartialEq)]
pub enum ConcatSyntax<Name> {
    Function(Name),
    Operator,
    WithSeparator(Name),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum BitwiseOperator {
    And,
    Or,
    Xor,
    ShiftLeft,
    ShiftRight,
    Not,
}

pub struct OutputColumn<'sql> {
    pub expression: BoundExpr,
    pub source_name: Cow<'sql, [u8]>,
    pub original_name: Option<Cow<'sql, [u8]>>,
    pub display_name: Cow<'sql, [u8]>,
    pub from_star: bool,
    pub explicit_alias: bool,
    pub parameter_template: Option<Box<ProjectionTemplate>>,
}

impl OutputColumn<'_> {
    pub(crate) fn reference(&self, index: super::OutputOrdinal) -> BoundExpr {
        BoundExpr::OutputColumn {
            index,
            return_type: self.expression.operand_type().cloned(),
            nullable: self.expression.nullable(),
            display_width: self.expression.width(),
        }
    }

    pub fn source_relation(&self) -> Option<super::RelationId> {
        match &self.expression {
            BoundExpr::Column(BoundColumnRef::Column(column)) => Some(column.relation),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AggregateFunction {
    Count,
    Sum,
    Avg,
    Min,
    Max,
    Stddev,
    StddevPop,
    StddevSamp,
    Variance,
    VarPop,
    VarSamp,
    BitAnd,
    BitOr,
    BitXor,
}

#[derive(Clone, PartialEq)]
pub struct Aggregate {
    pub function: AggregateFunction,
    pub distinct: bool,
    pub arguments: Vec<BoundExpr>,
    pub order: Vec<BoundOrder>,
    pub return_type: Option<LogicalType>,
    pub nullable: bool,
    pub display_width: catalog_metadata::ColumnWidth,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ArithmeticOperator {
    Add,
    Subtract,
    Multiply,
    Divide,
    IntegerDivide,
    Modulo,
}

#[derive(Clone, PartialEq)]
pub struct Arithmetic {
    pub operator: ArithmeticOperator,
    pub left: BoundExpr,
    pub right: BoundExpr,
    /// File-driven SET arithmetic gets its operand types during execution setup.
    pub return_type: Option<LogicalType>,
    pub nullable: bool,
    pub precision: i16,
}

#[derive(Clone, PartialEq)]
pub struct BoundCase {
    pub operand: Option<BoundExpr>,
    pub arms: Vec<[BoundExpr; 2]>,
    pub otherwise: BoundExpr,
    pub return_type: Option<LogicalType>,
    pub nullable: bool,
    pub display_width: catalog_metadata::ColumnWidth,
}

#[derive(Clone, PartialEq)]
pub enum BoundParameter {
    Prepare {
        index: usize,
        expected: Option<LogicalType>,
    },
    Value {
        index: usize,
        parameter_type: LogicalType,
    },
}

pub struct ProjectionTemplate {
    pub name: Vec<u8>,
    pub questions: Vec<usize>,
    pub parameters: Vec<usize>,
    pub negative_parameters: Vec<usize>,
    pub escaped_string: bool,
    pub null_literal: bool,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Comparison {
    Equal,
    NullSafeEqual,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ComparisonType {
    /// Compare the resolved scalar values using their value representation.
    #[default]
    Value,
    Text(TextCollation),
}

impl ComparisonType {
    pub fn collation(self) -> Option<TextCollation> {
        match self {
            Self::Value => None,
            Self::Text(collation) => Some(collation),
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum LogicalOperator {
    And,
    Or,
    Xor,
}

#[derive(Clone, PartialEq)]
pub enum BoundPredicate {
    NullTest {
        operand: BoundExpr,
        negated: bool,
    },
    AutoIncrementNullTest {
        operand: BoundExpr,
        match_last_insert_id: bool,
    },
    Compare {
        operator: Comparison,
        comparison_type: ComparisonType,
        left: BoundExpr,
        right: BoundExpr,
    },
    Like([BoundExpr; 3]),
    Logical {
        operator: LogicalOperator,
        operands: Vec<BoundExpr>,
    },
    Not(BoundExpr),
    Between {
        subject: BoundExpr,
        lower: BoundExpr,
        upper: BoundExpr,
        comparison_types: [ComparisonType; 2],
        negated: bool,
    },
    Membership {
        subject: BoundExpr,
        values: Vec<BoundExpr>,
        comparison_type: ComparisonType,
        negated: bool,
    },
    Exists {
        query: BoundExpr,
        negated: bool,
    },
    Truth(BoundExpr),
}

#[derive(Clone, PartialEq)]
pub enum CollationTarget {
    Known(LogicalType),
    /// File variables do not have an input declaration until import.
    Deferred(charset::TextCollation),
}

#[derive(Clone, PartialEq)]
pub enum CastOutput {
    Known {
        target: CastTarget,
        return_type: LogicalType,
        nullable: bool,
        width: catalog_metadata::ColumnWidth,
    },
    Deferred {
        syntax: CastSyntax,
        collation: Option<TextCollation>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TemporalKind {
    Date,
    Time,
    DateTime,
}

#[derive(Clone, PartialEq)]
pub enum TemporalLiteralValue {
    Encoded(i64),
    ZeroDate,
    Invalid(Box<[u8]>),
}

#[derive(Clone, PartialEq)]
pub struct BoundTemporalLiteral {
    pub kind: TemporalKind,
    pub value: TemporalLiteralValue,
    pub return_type: LogicalType,
}

#[derive(Clone, PartialEq)]
pub struct BoundOrder {
    pub expression: BoundExpr,
    pub descending: bool,
    pub nulls_first: bool,
}

pub struct BoundLimit {
    pub count: LimitValue,
    pub offset: Option<LimitValue>,
}

pub struct LimitValue {
    pub expression: BoundExpr,
    pub cast_signed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum WindowFunction {
    RowNumber,
    Rank,
    DenseRank,
    PercentRank,
    CumeDist,
    Ntile,
    FirstValue,
    LastValue,
    NthValue,
    Lead,
    Lag,
    Aggregate(AggregateFunction),
}

#[derive(Clone, PartialEq)]
pub struct Window {
    pub function: WindowFunction,
    pub arguments: Vec<BoundExpr>,
    pub distinct: bool,
    pub return_type: Option<LogicalType>,
    pub nullable: bool,
    pub display_width: catalog_metadata::ColumnWidth,
    pub specification: BoundWindowSpec,
    pub frame: Frame,
    pub frame_offsets: [Option<Box<BoundFrameOffset>>; 2],
    pub frame_written: bool,
    pub from_first: bool,
    pub ignore_nulls: bool,
}

#[derive(Clone, Default, PartialEq)]
pub struct BoundWindowSpec {
    pub partition: Vec<BoundExpr>,
    pub order: Vec<BoundOrder>,
    pub sort_text: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Frame {
    pub unit: FrameUnit,
    pub start: FrameBound,
    pub end: FrameBound,
}

#[derive(Clone, PartialEq)]
pub struct BoundFrameOffset {
    pub value: BoundExpr,
    pub interval_unit: Option<Box<BoundIntervalUnit>>,
}

#[derive(Clone, PartialEq)]
pub struct BoundIntervalUnit {
    pub unit: FrameIntervalUnit,
    pub spelling: Vec<u8>,
}

impl CastOutput {
    pub fn collation(&self) -> Option<TextCollation> {
        match self {
            Self::Known { return_type, .. } => crate::types::string_collation(return_type),
            Self::Deferred { collation, .. } => *collation,
        }
    }
}

impl BoundTemporalLiteral {
    pub fn zero_date(scalar: LogicalTypeId) -> Option<Self> {
        let kind = match scalar {
            LogicalTypeId::Date => TemporalKind::Date,
            LogicalTypeId::DateTime => TemporalKind::DateTime,
            _ => return None,
        };
        Some(Self {
            kind,
            value: TemporalLiteralValue::ZeroDate,
            return_type: if scalar == LogicalTypeId::Date {
                LogicalType::DATE
            } else {
                LogicalType::datetime(0)?
            },
        })
    }

    pub fn string_length(&self) -> i32 {
        let length = match self.kind {
            TemporalKind::Date => return 10,
            TemporalKind::DateTime => 19,
            TemporalKind::Time => {
                let value = match self.value {
                    TemporalLiteralValue::Encoded(value) => value,
                    _ => 0,
                };
                let extra_hour_digit = value.unsigned_abs() >= 100 * 60 * 60 * 1_000_000;
                8 + i32::from(value < 0) + i32::from(extra_hour_digit)
            }
        };
        length + i32::from(self.scale()) + i32::from(self.scale() > 0)
    }

    pub fn scale(&self) -> i16 {
        i16::from(self.return_type.fractional_seconds_precision().unwrap_or(0))
    }
}

impl Window {
    pub fn expressions(&self) -> impl Iterator<Item = &BoundExpr> {
        self.arguments
            .iter()
            .chain(&self.specification.partition)
            .chain(self.specification.order.iter().map(|key| &key.expression))
            .chain(
                self.frame_offsets
                    .iter()
                    .flatten()
                    .map(|offset| &offset.value),
            )
    }
}

impl ConcatSyntax<&str> {
    pub fn own_names(self) -> ConcatSyntax<Box<[u8]>> {
        match self {
            Self::Function(name) => ConcatSyntax::Function(name.as_bytes().into()),
            Self::Operator => ConcatSyntax::Operator,
            Self::WithSeparator(name) => ConcatSyntax::WithSeparator(name.as_bytes().into()),
        }
    }
}

fn result_text_coercibility<'a>(
    values: impl Iterator<Item = &'a BoundExpr>,
) -> CollationCoercibility {
    values
        .filter(|value| {
            value.operand_type().is_some_and(|column_type| {
                matches!(
                    column_type.id(),
                    LogicalTypeId::Varchar | LogicalTypeId::Char
                )
            })
        })
        .map(BoundExpr::collation_coercibility)
        .min()
        .unwrap_or(CollationCoercibility::Implicit)
}

impl BoundExpr {
    pub fn is_null_literal(&self) -> bool {
        matches!(self, Self::Null)
            || matches!(self, Self::Parameter(BoundParameter::Value { parameter_type, .. })
                if *parameter_type == LogicalType::NULL)
    }

    pub fn collation_coercibility(&self) -> CollationCoercibility {
        use CollationCoercibility::{Coercible, Explicit, Implicit};
        match self {
            Self::Collate { .. } => Explicit,
            Self::Literal(_) => Coercible,
            Self::Concat { operands, .. } => result_text_coercibility(operands.iter()),
            Self::Case(case) => result_text_coercibility(
                case.arms
                    .iter()
                    .map(|arm| &arm[1])
                    .chain(std::iter::once(&case.otherwise)),
            ),
            _ => Implicit,
        }
    }

    pub fn value_width(&self) -> usize {
        match self {
            Self::Row(items) => items.len(),
            Self::Subquery { width, .. } => *width,
            _ => 1,
        }
    }

    pub fn uses_parameter(&self) -> bool {
        match self {
            Self::Parameter(_) | Self::Subquery { .. } => true,
            Self::MatchAgainst { search, .. } => search.uses_parameter(),
            Self::ElasticMatch {
                columns,
                search,
                options,
            } => {
                search.uses_parameter()
                    || options.uses_parameter()
                    || columns.iter().any(|(_, boost)| boost.uses_parameter())
            }
            Self::Quantified { query, .. } => query.uses_parameter(),
            Self::Arithmetic(expression) => {
                expression.left.uses_parameter() || expression.right.uses_parameter()
            }
            Self::Case(case) => case.expressions().any(Self::uses_parameter),
            Self::Bitwise { operands, .. }
            | Self::Numeric { operands, .. }
            | Self::Round { operands, .. }
            | Self::Truncate { operands, .. }
            | Self::Power { operands, .. }
            | Self::Logarithm { operands, .. }
            | Self::IfNull { operands, .. }
            | Self::Concat { operands, .. }
            | Self::CaseConversion { operands, .. }
            | Self::StringLength { operands, .. }
            | Self::StringInteger { operands, .. }
            | Self::Trim { operands, .. }
            | Self::StringEdit { operands, .. }
            | Self::JsonDocument { operands, .. }
            | Self::Coalesce { operands, .. }
            | Self::NullIf { operands, .. } => operands.iter().any(Self::uses_parameter),
            Self::Negate(value)
            | Self::Cast { value, .. }
            | Self::Collate { value, .. }
            | Self::FromUnixTime { seconds: value, .. } => value.uses_parameter(),
            Self::UnixTimestamp { local, .. } => local.as_deref().is_some_and(Self::uses_parameter),
            Self::Aggregate(aggregate) => aggregate
                .arguments
                .iter()
                .chain(aggregate.order.iter().map(|key| &key.expression))
                .any(BoundExpr::uses_parameter),
            Self::Window(window) => window.expressions().any(BoundExpr::uses_parameter),
            Self::Predicate(predicate) => predicate.uses_parameter(),
            Self::Row(items) => items.iter().any(BoundExpr::uses_parameter),
            _ => false,
        }
    }

    /// Return the declaration of an already resolved scalar. Use
    /// try_return_type during binding, including for row-valued expressions.
    pub fn return_type(&self) -> &LogicalType {
        self.try_return_type().expect("resolved scalar")
    }

    /// SQL NULL has a declaration. Only an unresolved result, an unbound
    /// parameter or a non-scalar expression lacks one.
    pub fn try_return_type(&self) -> Option<&LogicalType> {
        static NULL: LogicalType = LogicalType::NULL;
        static I8: LogicalType = LogicalType::I8;
        static I32: LogicalType = LogicalType::I32;
        static I64: LogicalType = LogicalType::I64;
        static U64: LogicalType = LogicalType::U64;
        static F64: LogicalType = LogicalType::F64;
        Some(match self {
            Self::Null => &NULL,
            Self::Parameter(BoundParameter::Value { parameter_type, .. }) => parameter_type,
            Self::Parameter(BoundParameter::Prepare { .. })
            | Self::DateUnit(_)
            | Self::UserVariable(_)
            | Self::Quantified { .. }
            | Self::Row(_) => return None,
            Self::Boolean(_) => &I8,
            Self::Column(value) | Self::OuterColumn { value, .. } => {
                &value.descriptor().logical_type
            }
            Self::InsertedValue(column) => &column.column_type.logical_type,
            Self::DefaultColumn(column) => column.try_return_type()?,
            Self::SignedInteger { .. } => &I64,
            Self::UnsignedInteger { .. } => &U64,
            Self::Negate(operand) => match operand.as_ref() {
                Self::Literal(literal) if literal.form == super::LiteralForm::Decimal => {
                    &literal.return_type
                }
                _ => &I64,
            },
            Self::Collate {
                target: CollationTarget::Known(declaration),
                ..
            } => declaration,
            Self::Collate {
                target: CollationTarget::Deferred(_),
                ..
            } => return None,
            Self::MatchAgainst { .. } | Self::ElasticMatch { .. } | Self::MatchScore => &F64,
            Self::Predicate(predicate) => {
                if matches!(**predicate, BoundPredicate::Like(_)) {
                    &I64
                } else {
                    &I32
                }
            }
            Self::Cast {
                output: CastOutput::Known { return_type, .. },
                ..
            }
            | Self::JsonDocument {
                output: CastOutput::Known { return_type, .. },
                ..
            } => return_type,
            Self::Cast {
                output: CastOutput::Deferred { .. },
                ..
            }
            | Self::JsonDocument {
                output: CastOutput::Deferred { .. },
                ..
            } => return None,
            Self::Literal(literal) => &literal.return_type,
            Self::TemporalLiteral(literal) => &literal.return_type,
            Self::StatementTimestamp { return_type, .. }
            | Self::FromUnixTime { return_type, .. }
            | Self::UnixTimestamp { return_type, .. } => return_type,
            Self::InsertSelectColumn { return_type, .. }
            | Self::OuterOutput { return_type, .. }
            | Self::Subquery { return_type, .. }
            | Self::Numeric { return_type, .. }
            | Self::Round { return_type, .. }
            | Self::Truncate { return_type, .. }
            | Self::Power { return_type, .. }
            | Self::Logarithm { return_type, .. }
            | Self::StringEdit { return_type, .. }
            | Self::Trim { return_type, .. }
            | Self::StringLength { return_type, .. }
            | Self::StringInteger { return_type, .. }
            | Self::CaseConversion { return_type, .. }
            | Self::Concat { return_type, .. }
            | Self::IfNull { return_type, .. }
            | Self::Coalesce { return_type, .. }
            | Self::NullIf { return_type, .. }
            | Self::Bitwise { return_type, .. }
            | Self::OutputColumn { return_type, .. } => return_type.as_ref()?,
            Self::Arithmetic(arithmetic) => arithmetic.return_type.as_ref()?,
            Self::Case(case) => case.return_type.as_ref()?,
            Self::Aggregate(aggregate) => aggregate.return_type.as_ref()?,
            Self::Window(window) => window.return_type.as_ref()?,
        })
    }

    /// Build a slot only after its type is known. A prepared parameter
    /// can reserve a nullable slot before it has a concrete value.
    pub fn projection_column(&self) -> Option<::types::ColumnDesc> {
        let declaration = match self {
            Self::Parameter(BoundParameter::Prepare { expected, .. }) => expected.as_ref()?,
            _ => self.try_return_type()?,
        };
        Some(::types::ColumnDesc::new(
            declaration.clone(),
            self.nullable(),
        ))
    }

    pub fn nullable(&self) -> bool {
        match self {
            Self::StatementTimestamp { utc, .. } => !utc,
            Self::Column(value) | Self::OuterColumn { value, .. } => value.descriptor().nullable,
            Self::InsertedValue(value) => value.column_type.nullable,
            Self::DefaultColumn(value) | Self::Negate(value) => value.nullable(),
            Self::SignedInteger { .. }
            | Self::UnsignedInteger { .. }
            | Self::Literal(_)
            | Self::TemporalLiteral(_)
            | Self::Boolean(_) => false,
            Self::Parameter(BoundParameter::Value { parameter_type, .. }) => {
                parameter_type.id() == LogicalTypeId::Null
            }
            Self::Predicate(p) => p.nullable(),
            Self::Cast {
                output: CastOutput::Known { nullable, .. },
                ..
            }
            | Self::JsonDocument {
                output: CastOutput::Known { nullable, .. },
                ..
            } => *nullable,
            Self::InsertSelectColumn { nullable, .. }
            | Self::OuterOutput { nullable, .. }
            | Self::Subquery { nullable, .. }
            | Self::Numeric { nullable, .. }
            | Self::Round { nullable, .. }
            | Self::Truncate { nullable, .. }
            | Self::Power { nullable, .. }
            | Self::Logarithm { nullable, .. }
            | Self::StringEdit { nullable, .. }
            | Self::Trim { nullable, .. }
            | Self::StringLength { nullable, .. }
            | Self::StringInteger { nullable, .. }
            | Self::CaseConversion { nullable, .. }
            | Self::Concat { nullable, .. }
            | Self::IfNull { nullable, .. }
            | Self::Coalesce { nullable, .. }
            | Self::NullIf { nullable, .. }
            | Self::Bitwise { nullable, .. }
            | Self::OutputColumn { nullable, .. } => *nullable,
            Self::Arithmetic(arithmetic) => arithmetic.nullable,
            Self::Case(case) => case.nullable,
            Self::Aggregate(aggregate) => aggregate.nullable,
            Self::Window(window) => window.nullable,
            _ => true,
        }
    }

    pub(crate) fn width(&self) -> catalog_metadata::ColumnWidth {
        use catalog_metadata::ColumnWidth;
        match self {
            Self::Column(column) | Self::OuterColumn { value: column, .. } => column.width(),
            Self::InsertedValue(column) => column.width,
            Self::DefaultColumn(column) => column.width(),
            Self::Literal(literal) => ColumnWidth::Length(literal.bytes.len() as i32),
            Self::SignedInteger {
                length, precision, ..
            }
            | Self::UnsignedInteger {
                length, precision, ..
            } => ColumnWidth::Numeric {
                precision: *precision,
                length: i32::from(*length),
            },
            Self::Cast {
                output: CastOutput::Known { width, .. },
                ..
            }
            | Self::JsonDocument {
                output: CastOutput::Known { width, .. },
                ..
            } => *width,
            Self::Predicate(_) | Self::Boolean(_) => ColumnWidth::declared(1, 1),
            Self::UnixTimestamp { local, return_type } if return_type.is_integer() => {
                ColumnWidth::declared(if local.is_some() { 12 } else { 20 }, -1)
            }
            Self::Case(case) => case.display_width,
            Self::Window(window) => window.display_width,
            Self::Aggregate(aggregate) => aggregate.display_width,
            Self::Arithmetic(arithmetic) => {
                ColumnWidth::declared(arithmetic.precision, arithmetic.precision.into())
            }
            Self::Numeric { precision, .. }
            | Self::Round { precision, .. }
            | Self::Truncate { precision, .. }
            | Self::Power { precision, .. }
            | Self::Logarithm { precision, .. }
            | Self::StringLength { precision, .. }
            | Self::StringInteger { precision, .. } => {
                ColumnWidth::declared(*precision, (*precision).into())
            }
            Self::StringEdit { length, .. }
            | Self::Trim { length, .. }
            | Self::CaseConversion { length, .. }
            | Self::Concat { length, .. } => ColumnWidth::Length(*length),
            Self::InsertSelectColumn { display_width, .. }
            | Self::OuterOutput { display_width, .. }
            | Self::Subquery { display_width, .. }
            | Self::IfNull { display_width, .. }
            | Self::Coalesce { display_width, .. }
            | Self::NullIf { display_width, .. }
            | Self::OutputColumn { display_width, .. } => *display_width,
            _ => ColumnWidth::Default,
        }
    }

    /// Types eligible for implicit coercion. A bare NULL contributes no
    /// constraint. Unary minus is handled by rules that support signed input.
    pub(crate) fn operand_type(&self) -> Option<&LogicalType> {
        if matches!(self, Self::Negate(_)) {
            return None;
        }
        self.try_return_type()
            .filter(|declaration| declaration.id() != LogicalTypeId::Null)
    }

    pub(crate) fn precision(&self) -> i16 {
        self.width().precision(self.return_type())
    }

    pub(crate) fn length(&self) -> i32 {
        self.width().length(self.return_type())
    }
}

impl BoundPredicate {
    pub fn any_operand(&self, mut test: impl FnMut(&BoundExpr) -> bool) -> bool {
        match self {
            Self::NullTest { operand, .. }
            | Self::AutoIncrementNullTest { operand, .. }
            | Self::Not(operand)
            | Self::Truth(operand)
            | Self::Exists { query: operand, .. } => test(operand),
            Self::Compare { left, right, .. } => test(left) || test(right),
            Self::Like(operands) => operands.iter().any(test),
            Self::Logical { operands, .. } => operands.iter().any(test),
            Self::Between {
                subject,
                lower,
                upper,
                ..
            } => test(subject) || test(lower) || test(upper),
            Self::Membership {
                subject, values, ..
            } => test(subject) || values.iter().any(test),
        }
    }

    pub fn uses_parameter(&self) -> bool {
        self.any_operand(BoundExpr::uses_parameter)
    }

    pub fn nullable(&self) -> bool {
        if let Self::Like([subject, pattern, _]) = self {
            return subject.nullable() || pattern.nullable();
        }
        !matches!(
            self,
            Self::NullTest { .. }
                | Self::AutoIncrementNullTest {
                    match_last_insert_id: false,
                    ..
                }
                | Self::Exists { .. }
                | Self::Compare {
                    operator: Comparison::NullSafeEqual,
                    ..
                }
        ) && self.any_operand(BoundExpr::nullable)
    }
}

impl BoundCase {
    pub fn expressions(&self) -> impl Iterator<Item = &BoundExpr> {
        self.operand
            .iter()
            .chain(self.arms.iter().flatten())
            .chain(std::iter::once(&self.otherwise))
    }
}
