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

use sql_types::cast::CastTarget;
use sql_types::expression::{
    JsonDocumentFunction, NumericFunction, StringEditFunction, StringIntegerFunction, StringLengthKind, TrimFunction,
};
use sql_types::query::{FrameBound, FrameIntervalUnit, FrameUnit, FulltextMode};
use sql_types::column::{ColumnType, ScalarType, BINARY_COLLATION};
use sql_types::{
    IntegerType::{Signed, Unsigned},
    IntegerWidth::{Bits32, Bits64, Bits8},
    CollationCoercibility, DecimalType, FractionalSecondsPrecision, LogicalType, TextCollation,
};

use super::{BoundLiteral, ColumnRef, BoundColumnRef};

#[derive(Clone, PartialEq)]
pub enum BoundExpr {
    Null,
    Literal(Box<BoundLiteral>),
    TemporalLiteral(BoundTemporalLiteral),
    StatementTimestamp { utc: bool, precision: FractionalSecondsPrecision },
    FromUnixTime { seconds: Box<Self>, precision: FractionalSecondsPrecision },
    UnixTimestamp { local: Option<Box<Self>>, decimal: Option<DecimalType> },
    DateUnit(Vec<u8>),
    UserVariable(Vec<u8>),
    Boolean(bool),
    Parameter(BoundParameter),
    Column(BoundColumnRef),
    DefaultColumn(Box<BoundExpr>),
    InsertedValue(ColumnRef),
    InsertSelectColumn {
        index: usize,
        result_column_type: Option<ColumnType>,
        inserted_value: bool,
    },
    OuterColumn {
        levels: usize,
        value: BoundColumnRef,
    },
    OuterOutput {
        levels: usize,
        index: super::OutputOrdinal,
        result_column_type: Option<ColumnType>,
    },
    Subquery {
        index: usize,
        width: usize,
        result_column_type: Option<ColumnType>,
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
    LambdaParameter(usize),
    ArrayLambda {
        function: LambdaFunction,
        operands: Box<[BoundExpr]>,
        result_column_type: Option<ColumnType>,
    },
    Numeric {
        function: NumericFunction,
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        result_column_type: Option<ColumnType>,
    },
    Round {
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        result_column_type: Option<ColumnType>,
    },
    Truncate {
        operands: Box<[BoundExpr]>,
        result_column_type: Option<ColumnType>,
    },
    Power {
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        result_column_type: Option<ColumnType>,
    },
    Logarithm {
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        result_column_type: Option<ColumnType>,
    },
    StringEdit {
        function: StringEditFunction,
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        result_column_type: Option<ColumnType>,
    },
    Trim {
        function: TrimFunction,
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        result_column_type: Option<ColumnType>,
    },
    StringLength {
        kind: StringLengthKind,
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        result_column_type: Option<ColumnType>,
    },
    StringInteger {
        function: StringIntegerFunction,
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        result_column_type: Option<ColumnType>,
    },
    JsonDocument {
        function: JsonDocumentFunction,
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        result_column_type: Option<ColumnType>,
        returning_collation: u16,
    },
    CaseConversion {
        uppercase: bool,
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        result_column_type: Option<ColumnType>,
    },
    Concat {
        syntax: ConcatSyntax<Box<[u8]>>,
        operands: Box<[BoundExpr]>,
        result_column_type: Option<ColumnType>,
    },
    IfNull {
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        result_column_type: Option<ColumnType>,
    },
    Coalesce {
        operands: Box<[BoundExpr]>,
        result_column_type: Option<ColumnType>,
    },
    NullIf {
        name: Box<[u8]>,
        operands: Box<[BoundExpr]>,
        result_column_type: Option<ColumnType>,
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
    MapCall {
        function: MapFunction,
        operands: Box<[BoundExpr]>,
        result_column_type: Option<ColumnType>,
    },
    ArrayCall {
        function: ArrayFunction,
        operands: Box<[BoundExpr]>,
        result_column_type: Option<ColumnType>,
    },
    VectorCall {
        function: VectorFunction,
        operands: Box<[BoundExpr]>,
        result_column_type: Option<ColumnType>,
    },
    Bitwise {
        operator: BitwiseOperator,
        operands: Box<[BoundExpr]>,
        result_column_type: Option<ColumnType>,
    },
    Cast {
        value: Box<BoundExpr>,
        target: CastTarget,
        output: CastOutput,
    },
    Collate {
        value: Box<BoundExpr>,
        collation: u16,
        result_column_type: Option<ColumnType>,
    },
    Case(Box<BoundCase>),
    Aggregate(Box<Aggregate>),
    Window(Box<Window>),
    Predicate(Box<BoundPredicate>),
    Row(Vec<BoundExpr>),
    OutputColumn {
        index: super::OutputOrdinal,
        result_column_type: Option<ColumnType>,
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
    pub fn source_relation(&self) -> Option<super::RelationId> {
        match self.expression {
            BoundExpr::Column(BoundColumnRef::Column(column)) => Some(column.relation),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum AggregateFunction {
    Count,
    ArrayAgg,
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
    pub result_column_type: Option<ColumnType>,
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
    pub result_column_type: Option<ColumnType>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ArrayFunction {
    Construct,
    Length,
    Cardinality,
    Sum,
    Average,
    Min,
    Max,
    Contains,
    Membership,
    ElementAt,
    Position,
    ToString,
    Concat,
    Distinct,
    Compact,
    Sort,
    Slice,
    Append,
    Prepend,
    Remove,
    Overlaps,
    ContainsAll,
    Difference,
    Range,
    Union,
    Intersect,
    Except,
}

#[derive(Clone, PartialEq)]
pub struct BoundCase {
    pub operand: Option<BoundExpr>,
    pub arms: Vec<[BoundExpr; 2]>,
    pub otherwise: BoundExpr,
    pub result_column_type: Option<ColumnType>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LambdaFunction {
    Map,
    Filter,
    First,
    SortBy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MapFunction {
    Construct,
    Keys,
    Values,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorFunction {
    L1Distance,
    L2Distance,
    L2Squared,
    CosineDistance,
    InnerProduct,
    NegativeInnerProduct,
    L2Similarity,
    CosineSimilarity,
    InnerProductSimilarity,
    Distance,
    Similarity,
    Dimensions,
    Norm,
}

/// Result information available on the bound tree before physical lowering.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BoundExprType {
    Resolved { logical_type: LogicalType, nullable: bool },
    Parameter { expected: Option<LogicalType> },
    Unresolved,
    Unrepresentable,
}

#[derive(Clone, PartialEq)]
pub enum BoundParameter {
    Prepare { index: usize, expected: Option<LogicalType> },
    Value { index: usize, parameter_type: ParameterType },
}

#[derive(Clone, Copy, PartialEq)]
pub enum ParameterType {
    Null,
    Scalar(ColumnType),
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

#[derive(Clone, Copy, PartialEq)]
pub enum CastOutput {
    Known(ColumnType),
    Deferred { collation: u16 },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TemporalKind {
    Date,
    Time,
    DateTime,
    MysqlDate,
    MysqlDateTime,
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
    pub scale: i16,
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
    pub result_column_type: Option<ColumnType>,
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
    pub fn collation(self) -> u16 {
        match self {
            Self::Known(column_type) => column_type.collation,
            Self::Deferred { collation } => collation,
        }
    }

    pub fn scalar_type(self) -> Option<ColumnType> {
        match self {
            Self::Known(column_type) => Some(column_type),
            Self::Deferred { .. } => None,
        }
    }
}

impl TemporalKind {
}

impl BoundTemporalLiteral {
    pub fn zero_date(scalar: ScalarType) -> Option<Self> {
        let kind = match scalar {
            ScalarType::Date => TemporalKind::Date,
            ScalarType::DateTime => TemporalKind::DateTime,
            ScalarType::MysqlDate => TemporalKind::MysqlDate,
            ScalarType::MysqlDateTime => TemporalKind::MysqlDateTime,
            _ => return None,
        };
        Some(Self {
            kind,
            value: TemporalLiteralValue::ZeroDate,
            scale: 0,
        })
    }

    pub fn string_length(&self) -> i32 {
        let length = match self.kind {
            TemporalKind::Date | TemporalKind::MysqlDate => return 10,
            TemporalKind::DateTime | TemporalKind::MysqlDateTime => 19,
            TemporalKind::Time => {
                let value = match self.value {
                    TemporalLiteralValue::Encoded(value) => value,
                    _ => 0,
                };
                let extra_hour_digit = value.unsigned_abs() >= 100 * 60 * 60 * 1_000_000;
                8 + i32::from(value < 0) + i32::from(extra_hour_digit)
            }
        };
        length + i32::from(self.scale) + i32::from(self.scale > 0)
    }

    pub fn column_type(&self) -> ColumnType {
        ColumnType {
            scalar: match self.kind {
                TemporalKind::Date => ScalarType::Date,
                TemporalKind::Time => ScalarType::Time,
                TemporalKind::DateTime => ScalarType::DateTime,
                TemporalKind::MysqlDate => ScalarType::MysqlDate,
                TemporalKind::MysqlDateTime => ScalarType::MysqlDateTime,
            },
            nullable: false,
            precision: -1,
            scale: self.scale,
            length: -1,
            length_in_characters: false,
            collation: BINARY_COLLATION,
        }
    }
}

impl Window {
    pub fn result_column_type(&self) -> Option<ColumnType> {
        self.result_column_type
    }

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

fn result_text_coercibility<'a>(values: impl Iterator<Item = &'a BoundExpr>) -> CollationCoercibility {
    values.filter(|value| value.scalar_type().is_some_and(|column_type| {
        matches!(column_type.scalar, ScalarType::Varchar | ScalarType::Character)
    })).map(BoundExpr::collation_coercibility)
        .min().unwrap_or(CollationCoercibility::Implicit)
}

impl BoundExpr {
    pub fn collation_coercibility(&self) -> CollationCoercibility {
        use CollationCoercibility::{Coercible, Explicit, Implicit};
        match self {
            Self::Collate { .. } => Explicit,
            Self::Literal(_) => Coercible,
            Self::Concat { operands, .. } => result_text_coercibility(operands.iter()),
            Self::Case(case) => result_text_coercibility(
                case.arms.iter().map(|arm| &arm[1]).chain(std::iter::once(&case.otherwise)),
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
            | Self::NullIf { operands, .. }
            | Self::ArrayCall { operands, .. }
            | Self::ArrayLambda { operands, .. }
            | Self::MapCall { operands, .. }
            | Self::VectorCall { operands, .. } => operands.iter().any(Self::uses_parameter),
            Self::Negate(value) | Self::Cast { value, .. } | Self::Collate { value, .. }
            | Self::FromUnixTime { seconds: value, .. } => {
                value.uses_parameter()
            }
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

    pub fn result_type(&self) -> BoundExprType {
        use BoundExprType::{Parameter, Resolved, Unresolved};
        match self {
            Self::Null | Self::Parameter(BoundParameter::Value { parameter_type: ParameterType::Null, .. }) => {
                Resolved { logical_type: LogicalType::NULL, nullable: true }
            }
            Self::Parameter(BoundParameter::Prepare { expected, .. }) => Parameter { expected: expected.clone() },
            Self::Negate(operand) => match operand.as_ref() {
                Self::Literal(literal) if literal.form == super::LiteralForm::Decimal => {
                    operand.result_type()
                }
                _ => Resolved {
                    logical_type: LogicalType::BIGINT,
                    nullable: operand.scalar_type().is_none_or(|operand_type| operand_type.nullable),
                },
            },
            Self::Numeric { function: NumericFunction::Abs, operands, .. }
            | Self::Round { operands, .. }
                if matches!(operands.first(), Some(Self::Null)) =>
            {
                Resolved { logical_type: LogicalType::NULL, nullable: true }
            }
            Self::StringLength { kind: StringLengthKind::Characters, operands, result_column_type: None, .. }
                if matches!(operands.as_ref(), [input]
                    if matches!(input.result_type(), Resolved { logical_type, .. } if logical_type == LogicalType::NULL)) =>
            {
                Resolved { logical_type: LogicalType::NULL, nullable: true }
            }
            Self::Case(case) if case.result_column_type.is_none() && matches!(case.otherwise, Self::Null)
                && case.arms.iter().all(|[_, value]| matches!(value, Self::Null)) =>
            {
                Resolved { logical_type: LogicalType::NULL, nullable: true }
            }
            _ => {
                let Some(column_type) = self.scalar_type() else {
                    return Unresolved;
                };
                let coercibility = self.collation_coercibility();
                match column_type.logical_type(coercibility) {
                    Some(logical_type) => Resolved { logical_type, nullable: column_type.nullable },
                    None => BoundExprType::Unrepresentable,
                }
            }
        }
    }

    pub fn scalar_type(&self) -> Option<ColumnType> {
        let (scalar, length, precision) = match self {
            Self::DefaultColumn(column) => return column.scalar_type(),
            Self::InsertedValue(column) => return Some(column.column_type),
            Self::InsertSelectColumn { result_column_type, .. } => return *result_column_type,
            Self::Column(value) | Self::OuterColumn { value, .. } => {
                let column_type = value.column_type();
                return (column_type.scalar != ScalarType::Untyped).then_some(column_type);
            }
            Self::Parameter(BoundParameter::Value {
                parameter_type: ParameterType::Scalar(column_type),
                ..
            }) => return Some(*column_type),
            Self::SignedInteger {
                length, precision, ..
            } => (ScalarType::Integer(Signed(Bits64)), *length, *precision),
            Self::UnsignedInteger {
                length, precision, ..
            } => (ScalarType::Integer(Unsigned(Bits64)), *length, *precision),
            Self::Arithmetic(expression) => return expression.result_column_type,
            Self::Cast { output, .. } => return output.scalar_type(),
            Self::Collate { result_column_type, .. } => return *result_column_type,
            Self::Numeric { result_column_type, .. }
            | Self::Round { result_column_type, .. }
            | Self::IfNull { result_column_type, .. }
            | Self::Coalesce { result_column_type, .. }
            | Self::Truncate { result_column_type, .. }
            | Self::Power { result_column_type, .. }
            | Self::Logarithm { result_column_type, .. }
            | Self::JsonDocument { result_column_type, .. }
            | Self::NullIf { result_column_type, .. }
            | Self::Concat { result_column_type, .. }
            | Self::CaseConversion { result_column_type, .. }
            | Self::StringLength { result_column_type, .. }
            | Self::StringInteger { result_column_type, .. }
            | Self::Trim { result_column_type, .. }
            | Self::StringEdit { result_column_type, .. } => return *result_column_type,
            Self::MatchAgainst { .. } | Self::ElasticMatch { .. } | Self::MatchScore => {
                return Some(ColumnType {
                    scalar: ScalarType::Float64,
                    nullable: true,
                    precision: -1,
                    scale: -1,
                    length: -1,
                    length_in_characters: false,
                    collation: BINARY_COLLATION,
                })
            }
            Self::MapCall { result_column_type, .. }
            | Self::ArrayCall { result_column_type, .. }
            | Self::ArrayLambda { result_column_type, .. }
            | Self::VectorCall { result_column_type, .. } => return *result_column_type,
            Self::Bitwise { result_column_type, .. } => return *result_column_type,
            Self::Case(case) => return case.result_column_type,
            Self::Literal(literal) => return Some(literal.column_type),
            Self::TemporalLiteral(literal) => return Some(literal.column_type()),
            Self::StatementTimestamp { utc, precision } => return Some(ColumnType {
                scalar: ScalarType::DateTime,
                nullable: !utc,
                precision: -1,
                scale: i16::from(precision.digits()),
                length: -1,
                length_in_characters: false,
                collation: BINARY_COLLATION,
            }),
            Self::FromUnixTime { precision, .. } => return Some(ColumnType {
                scalar: ScalarType::DateTime,
                nullable: true,
                precision: -1,
                scale: i16::from(precision.digits()),
                length: -1,
                length_in_characters: false,
                collation: BINARY_COLLATION,
            }),
            Self::UnixTimestamp { local, decimal } => return Some(ColumnType {
                scalar: if decimal.is_some() { ScalarType::Decimal } else { ScalarType::Integer(Signed(Bits64)) },
                nullable: true,
                precision: decimal.map_or(if local.is_some() { 12 } else { 20 }, |decimal_type| {
                    i16::from(decimal_type.precision())
                }),
                scale: decimal.map_or(0, |decimal_type| i16::from(decimal_type.scale())),
                length: -1,
                length_in_characters: false,
                collation: BINARY_COLLATION,
            }),
            Self::Aggregate(aggregate) => return aggregate.result_column_type,
            Self::Window(window) => return window.result_column_type(),
            Self::OutputColumn { result_column_type, .. }
            | Self::OuterOutput { result_column_type, .. }
            | Self::Subquery { result_column_type, .. } => return *result_column_type,
            Self::Predicate(predicate) => return Some(predicate.column_type()),
            Self::Boolean(_) => (ScalarType::Integer(Signed(Bits8)), 1, 1),
            Self::Null
            | Self::Negate(_)
            | Self::DateUnit(_)
            | Self::UserVariable(_)
            | Self::Parameter(_)
            | Self::Row(_)
            | Self::Quantified { .. }
            | Self::LambdaParameter(_) => return None,
        };
        Some(ColumnType {
            scalar,
            nullable: false,
            precision,
            scale: 0,
            length: i32::from(length),
            length_in_characters: false,
            collation: BINARY_COLLATION,
        })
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

    pub fn column_type(&self) -> ColumnType {
        if let Self::Like([subject, pattern, _]) = self {
            return ColumnType {
                scalar: ScalarType::Integer(Signed(sql_types::IntegerWidth::Bits64)),
                nullable: [subject, pattern]
                    .iter()
                    .any(|value| value.scalar_type().is_none_or(|column_type| column_type.nullable)),
                precision: 1,
                scale: 0,
                length: 1,
                length_in_characters: false,
                collation: 63,
            };
        }
        let nullable = !matches!(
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
        ) && self
            .any_operand(|value| value.scalar_type().is_none_or(|column_type| column_type.nullable));
        ColumnType {
            scalar: ScalarType::Integer(Signed(Bits32)),
            nullable,
            precision: 1,
            scale: 0,
            length: 1,
            length_in_characters: false,
            collation: 63,
        }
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
