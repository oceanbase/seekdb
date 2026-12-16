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
    CollationCoercibility, DecimalType, FractionalSecondsPrecision, SqlType, TextCollation,
};

use super::{Literal, Var, ColumnRef};

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SubqueryKind {
    Scalar,
    Set,
    Array,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Expr {
    Null,
    Literal(Box<Literal>),
    TemporalLiteral(BoundTemporalLiteral),
    StatementTimestamp { utc: bool, with_zone: bool, precision: FractionalSecondsPrecision },
    #[serde(skip)]
    FromUnixTime { seconds: Box<Self>, precision: FractionalSecondsPrecision },
    #[serde(skip)]
    UnixTimestamp { local: Option<Box<Self>>, decimal: Option<DecimalType> },
    #[serde(skip)]
    DateUnit(Vec<u8>),
    #[serde(skip)]
    UserVariable(Vec<u8>),
    Boolean(bool),
    #[serde(skip)]
    Parameter(BoundParameter),
    Column(ColumnRef),
    #[serde(skip)]
    DefaultColumn(Box<Expr>),
    #[serde(skip)]
    InsertedValue(Var),
    #[serde(skip)]
    InsertSelectColumn {
        index: usize,
        ty: Option<ColumnType>,
        inserted_value: bool,
    },
    OuterColumn {
        levels: usize,
        value: ColumnRef,
    },
    OuterOutput {
        levels: usize,
        index: super::OutputOrdinal,
        ty: Option<ColumnType>,
    },
    Subquery {
        logical_type: Option<sql_types::postgres::TypeRef>,
        index: usize,
        width: usize,
        ty: Option<ColumnType>,
        kind: SubqueryKind,
    },
    Quantified {
        query: Box<Expr>,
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
    Negate(Box<Expr>),
    #[serde(skip)]
    LambdaParameter(usize),
    #[serde(skip)]
    ArrayLambda {
        function: LambdaFunction,
        operands: Box<[Expr]>,
        ty: Option<ColumnType>,
    },
    Numeric {
        function: NumericFunction,
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        ty: Option<ColumnType>,
    },
    Round {
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        ty: Option<ColumnType>,
    },
    Truncate {
        operands: Box<[Expr]>,
        ty: Option<ColumnType>,
    },
    Power {
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        ty: Option<ColumnType>,
    },
    Logarithm {
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        ty: Option<ColumnType>,
    },
    StringEdit {
        function: StringEditFunction,
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        ty: Option<ColumnType>,
    },
    #[serde(skip)]
    Trim {
        function: TrimFunction,
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        ty: Option<ColumnType>,
    },
    StringLength {
        kind: StringLengthKind,
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        ty: Option<ColumnType>,
    },
    #[serde(skip)]
    StringInteger {
        function: StringIntegerFunction,
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        ty: Option<ColumnType>,
    },
    #[serde(skip)]
    JsonDocument {
        function: JsonDocumentFunction,
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        ty: Option<ColumnType>,
        returning_collation: u16,
    },
    CaseConversion {
        uppercase: bool,
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        ty: Option<ColumnType>,
    },
    Concat {
        syntax: ConcatSyntax<Box<[u8]>>,
        operands: Box<[Expr]>,
        ty: Option<ColumnType>,
    },
    IfNull {
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        ty: Option<ColumnType>,
    },
    Coalesce {
        operands: Box<[Expr]>,
        ty: Option<ColumnType>,
    },
    NullIf {
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        ty: Option<ColumnType>,
    },
    #[serde(skip)]
    MatchAgainst {
        mode: FulltextMode,
        columns: Box<[ColumnRef]>,
        search: Box<Expr>,
    },
    #[serde(skip)]
    ElasticMatch {
        columns: Box<[(ColumnRef, Expr)]>,
        search: Box<Expr>,
        options: Box<Expr>,
    },
    #[serde(skip)]
    MatchScore,
    #[serde(skip)]
    MapCall {
        function: MapFunction,
        operands: Box<[Expr]>,
        ty: Option<ColumnType>,
    },
    #[serde(skip)]
    ArrayCall {
        function: ArrayFunction,
        operands: Box<[Expr]>,
        ty: Option<ColumnType>,
    },
    #[serde(skip)]
    VectorCall {
        function: VectorFunction,
        operands: Box<[Expr]>,
        ty: Option<ColumnType>,
    },
    Bitwise {
        operator: BitwiseOperator,
        operands: Box<[Expr]>,
        ty: Option<ColumnType>,
    },
    Call {
        function: crate::Function,
        #[serde(skip)]
        sql: Option<std::sync::Arc<crate::SqlFunction>>,
        operands: Box<[Expr]>,
        result: sql_types::postgres::TypeRef,
        ty: ColumnType,
    },
    #[serde(skip)]
    Cast {
        value: Box<Expr>,
        target: CastTarget,
        output: CastOutput,
    },
    Collate {
        value: Box<Expr>,
        collation: u16,
        ty: Option<ColumnType>,
    },
    Case(Box<CaseExpr>),
    Aggregate(Box<Aggregate>),
    Window(Box<Window>),
    Predicate(Box<Predicate>),
    Row(Vec<Expr>),
    OutputRef {
        index: super::OutputOrdinal,
        ty: Option<ColumnType>,
    },
}

#[derive(Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum ConcatSyntax<Name> {
    Function(Name),
    Operator,
    WithSeparator(Name),
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum BitwiseOperator {
    And,
    Or,
    Xor,
    ShiftLeft,
    ShiftRight,
    Not,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct TargetEntry<'sql> {
    /// Resolved before rewrites. Preserve it even if the projection is folded.
    pub logical_type: Option<sql_types::postgres::TypeRef>,
    pub expression: Expr,
    pub source_name: Cow<'sql, [u8]>,
    pub original_name: Option<Cow<'sql, [u8]>>,
    pub display_name: Cow<'sql, [u8]>,
    pub from_star: bool,
    pub explicit_alias: bool,
    #[serde(skip)]
    pub parameter_template: Option<Box<ProjectionTemplate>>,
}

impl TargetEntry<'_> {
    pub fn source_relation(&self) -> Option<super::RelationIndex> {
        match self.expression {
            Expr::Column(ColumnRef::Column(column)) => Some(column.relation),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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
    StringAgg,
}

impl AggregateFunction {
    pub fn name(self) -> &'static str {
        use AggregateFunction::*;
        match self {
            Count => "count",
            ArrayAgg => "array_agg",
            Sum => "sum",
            Avg => "avg",
            Min => "min",
            Max => "max",
            Stddev => "stddev",
            StddevPop => "stddev_pop",
            StddevSamp => "stddev_samp",
            Variance => "variance",
            VarPop => "var_pop",
            VarSamp => "var_samp",
            BitAnd => "bit_and",
            BitOr => "bit_or",
            BitXor => "bit_xor",
            StringAgg => "string_agg",
        }
    }
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Aggregate {
    pub function: AggregateFunction,
    pub distinct: bool,
    pub arguments: Vec<Expr>,
    pub order: Vec<SortKey>,
    pub ty: Option<ColumnType>,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ArithmeticOperator {
    Add,
    Subtract,
    Multiply,
    Divide,
    IntegerDivide,
    Modulo,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Arithmetic {
    pub operator: ArithmeticOperator,
    pub left: Expr,
    pub right: Expr,
    /// File-driven SET arithmetic gets its operand types during execution setup.
    pub ty: Option<ColumnType>,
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

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CaseExpr {
    pub comparison_type: ComparisonType,
    pub operand: Option<Expr>,
    pub arms: Vec<[Expr; 2]>,
    pub otherwise: Expr,
    pub ty: Option<ColumnType>,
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExprType {
    Resolved { ty: SqlType, nullable: bool },
    Parameter { expected: Option<SqlType> },
    Unresolved,
    Unrepresentable,
}

#[derive(Clone, Copy, PartialEq)]
pub enum BoundParameter {
    Prepare {
        index: usize,
        expected: Option<SqlType>,
        logical_type: Option<sql_types::postgres::TypeRef>,
    },
    Value { index: usize, ty: ParameterType },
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

pub use sql_types::postgres::Comparison;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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

#[derive(Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum LogicalOperator {
    And,
    Or,
    Xor,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Predicate {
    NullTest {
        operand: Expr,
        negated: bool,
    },
    #[serde(skip)]
    AutoIncrementNullTest {
        operand: Expr,
        match_last_insert_id: bool,
    },
    Compare {
        operator: Comparison,
        comparison_type: ComparisonType,
        left: Expr,
        right: Expr,
    },
    Like([Expr; 3]),
    Logical {
        operator: LogicalOperator,
        operands: Vec<Expr>,
    },
    Not(Expr),
    Between {
        subject: Expr,
        lower: Expr,
        upper: Expr,
        comparison_types: [ComparisonType; 2],
        operators: [Comparison; 2],
        negated: bool,
    },
    Membership {
        subject: Expr,
        values: Vec<Expr>,
        comparison_type: ComparisonType,
        operator: Comparison,
        negated: bool,
    },
    Exists {
        query: Expr,
        negated: bool,
    },
    Truth(Expr),
}

#[derive(Clone, Copy, PartialEq)]
pub enum CastOutput {
    Known(ColumnType),
    Deferred { collation: u16 },
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum TemporalKind {
    Date,
    Time,
    DateTime,
    MysqlDate,
    MysqlDateTime,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum TemporalLiteralValue {
    Encoded(i64),
    ZeroDate,
    Invalid(Box<[u8]>),
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BoundTemporalLiteral {
    pub kind: TemporalKind,
    pub value: TemporalLiteralValue,
    pub scale: i16,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SortKey {
    pub expression: Expr,
    pub descending: bool,
    pub nulls_first: bool,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct Limit {
    pub count: LimitValue,
    pub offset: Option<LimitValue>,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct LimitValue {
    pub expression: Expr,
    pub cast_signed: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Window {
    pub function: WindowFunction,
    pub arguments: Vec<Expr>,
    pub distinct: bool,
    pub ty: Option<ColumnType>,
    pub specification: WindowSpec,
    pub frame: Frame,
    pub frame_offsets: [Option<Box<BoundFrameOffset>>; 2],
    pub frame_written: bool,
    pub from_first: bool,
    pub ignore_nulls: bool,
}

#[derive(Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct WindowSpec {
    pub partition: Vec<Expr>,
    pub order: Vec<SortKey>,
    pub sort_text: Vec<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Frame {
    pub unit: FrameUnit,
    pub start: FrameBound,
    pub end: FrameBound,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BoundFrameOffset {
    pub value: Expr,
    pub interval_unit: Option<Box<BoundIntervalUnit>>,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BoundIntervalUnit {
    pub unit: FrameIntervalUnit,
    pub spelling: Vec<u8>,
}

impl CastOutput {
    pub fn collation(self) -> u16 {
        match self {
            Self::Known(ty) => ty.collation,
            Self::Deferred { collation } => collation,
        }
    }

    pub fn scalar_type(self) -> Option<ColumnType> {
        match self {
            Self::Known(ty) => Some(ty),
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

    pub fn ty(&self) -> ColumnType {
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
    pub fn ty(&self) -> Option<ColumnType> {
        self.ty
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

fn result_text_coercibility<'a>(values: impl Iterator<Item = &'a Expr>) -> CollationCoercibility {
    values.filter(|value| value.scalar_type().is_some_and(|ty| {
        matches!(ty.scalar, ScalarType::Varchar | ScalarType::Character)
    })).map(Expr::collation_coercibility)
        .min().unwrap_or(CollationCoercibility::Implicit)
}

impl Expr {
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
        matches!(self, Self::Parameter(_) | Self::Subquery { .. })
            || self.any_operand(Self::uses_parameter)
    }

    /// Classify the whole tree, including calls beneath casts, predicates
    /// and CASE arms. The catalog has already selected each procedure.
    pub fn exceeds_volatility(&self, limit: sql_types::postgres::routines::Volatility) -> bool {
        use sql_types::postgres::routines::Volatility;
        use sql_types::postgres::Builtin::{Regclass, Text, Varchar, Bpchar};
        let local = match self {
            Self::Call { function: crate::Function::Cast | crate::Function::AssignmentCast, operands, result, .. }
                if matches!((operands.first().and_then(Self::logical_type).and_then(|ty| ty.builtin()), result.builtin()),
                    (Some(Regclass), Some(Text | Varchar | Bpchar)) | (Some(Text | Varchar | Bpchar), Some(Regclass))) =>
                Volatility::Stable,
            Self::Call { sql: Some(f), operands, .. } => {
                if let Some(inlined) = f.inline(operands) {
                    return inlined.exceeds_volatility(limit);
                }
                f.volatility
            }
            Self::Call { function, .. } => function.implementation()
                .map_or(Volatility::Immutable, |implementation| implementation.volatility()),
            Self::StatementTimestamp { .. } | Self::UnixTimestamp { local: None, .. } => Volatility::Stable,
            _ => Volatility::Immutable,
        };
        local > limit || self.any_operand(|operand| operand.exceeds_volatility(limit))
    }

    pub fn result_type(&self) -> ExprType {
        use ExprType::{Parameter, Resolved, Unresolved};
        match self {
            Self::Null | Self::Parameter(BoundParameter::Value { ty: ParameterType::Null, .. }) => {
                Resolved { ty: SqlType::Null, nullable: true }
            }
            Self::Parameter(BoundParameter::Prepare { expected, .. }) => Parameter { expected: *expected },
            Self::Negate(operand) => match operand.as_ref() {
                Self::Literal(literal) if literal.form == super::LiteralForm::Decimal => {
                    operand.result_type()
                }
                _ => Resolved {
                    ty: SqlType::Integer(Signed(Bits64)),
                    nullable: operand.scalar_type().is_none_or(|ty| ty.nullable),
                },
            },
            Self::Numeric { function: NumericFunction::Abs, operands, .. }
            | Self::Round { operands, .. }
                if matches!(operands.first(), Some(Self::Null)) =>
            {
                Resolved { ty: SqlType::Null, nullable: true }
            }
            Self::StringLength { kind: StringLengthKind::Characters, operands, ty: None, .. }
                if matches!(operands.as_ref(), [input]
                    if matches!(input.result_type(), Resolved { ty: SqlType::Null, .. })) =>
            {
                Resolved { ty: SqlType::Null, nullable: true }
            }
            Self::Case(case) if case.ty.is_none() && matches!(case.otherwise, Self::Null)
                && case.arms.iter().all(|[_, value]| matches!(value, Self::Null)) =>
            {
                Resolved { ty: SqlType::Null, nullable: true }
            }
            _ => {
                let Some(ty) = self.scalar_type() else {
                    return Unresolved;
                };
                let coercibility = self.collation_coercibility();
                match ty.sql_type(coercibility) {
                    Some(sql_type) => Resolved { ty: sql_type, nullable: ty.nullable },
                    None => ExprType::Unrepresentable,
                }
            }
        }
    }

    pub fn scalar_type(&self) -> Option<ColumnType> {
        let (scalar, length, precision) = match self {
            Self::DefaultColumn(column) => return column.scalar_type(),
            Self::InsertedValue(column) => return Some(column.ty),
            Self::InsertSelectColumn { ty, .. } => return *ty,
            Self::Column(value) | Self::OuterColumn { value, .. } => {
                let ty = value.ty();
                return (ty.scalar != ScalarType::Untyped).then_some(ty);
            }
            Self::Parameter(BoundParameter::Value {
                ty: ParameterType::Scalar(ty),
                ..
            }) => return Some(*ty),
            Self::SignedInteger {
                length, precision, ..
            } => (ScalarType::Integer(Signed(Bits64)), *length, *precision),
            Self::UnsignedInteger {
                length, precision, ..
            } => (ScalarType::Integer(Unsigned(Bits64)), *length, *precision),
            Self::Arithmetic(expression) => return expression.ty,
            Self::Call { ty, .. } => return Some(*ty),
            Self::Cast { output, .. } => return output.scalar_type(),
            Self::Collate { ty, .. } => return *ty,
            Self::Numeric { ty, .. }
            | Self::Round { ty, .. }
            | Self::IfNull { ty, .. }
            | Self::Coalesce { ty, .. }
            | Self::Truncate { ty, .. }
            | Self::Power { ty, .. }
            | Self::Logarithm { ty, .. }
            | Self::JsonDocument { ty, .. }
            | Self::NullIf { ty, .. }
            | Self::Concat { ty, .. }
            | Self::CaseConversion { ty, .. }
            | Self::StringLength { ty, .. }
            | Self::StringInteger { ty, .. }
            | Self::Trim { ty, .. }
            | Self::StringEdit { ty, .. } => return *ty,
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
            Self::MapCall { ty, .. }
            | Self::ArrayCall { ty, .. }
            | Self::ArrayLambda { ty, .. }
            | Self::VectorCall { ty, .. } => return *ty,
            Self::Bitwise { ty, .. } => return *ty,
            Self::Case(case) => return case.ty,
            Self::Literal(literal) => return Some(literal.ty),
            Self::TemporalLiteral(literal) => return Some(literal.ty()),
            Self::StatementTimestamp { utc, precision, .. } => return Some(ColumnType {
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
                precision: decimal.map_or(if local.is_some() { 12 } else { 20 }, |ty| i16::from(ty.precision())),
                scale: decimal.map_or(0, |ty| i16::from(ty.scale())),
                length: -1,
                length_in_characters: false,
                collation: BINARY_COLLATION,
            }),
            Self::Aggregate(aggregate) => return aggregate.ty,
            Self::Window(window) => return window.ty(),
            Self::OutputRef { ty, .. }
            | Self::OuterOutput { ty, .. }
            | Self::Subquery { ty, .. } => return *ty,
            Self::Predicate(predicate) => return Some(predicate.ty()),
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

impl Predicate {

    pub fn uses_parameter(&self) -> bool {
        self.any_operand(Expr::uses_parameter)
    }

    pub fn ty(&self) -> ColumnType {
        if let Self::Like([subject, pattern, _]) = self {
            return ColumnType {
                scalar: ScalarType::Integer(Signed(sql_types::IntegerWidth::Bits64)),
                nullable: [subject, pattern]
                    .iter()
                    .any(|value| value.scalar_type().is_none_or(|ty| ty.nullable)),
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
                    operator: Comparison::NullSafeEq,
                    ..
                }
        ) && self
            .any_operand(|value| value.scalar_type().is_none_or(|ty| ty.nullable));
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

// Keep inspection and substitution on the same operand tree. Both walks
// must include nested predicates, CASE arms, sort keys and window frames.
macro_rules! operands {
    ($any:ident, $expressions:ident, $iter:ident, $deref:ident $(, $m:tt)?) => {
        impl Window {
            pub fn $expressions(&$($m)? self) -> impl Iterator<Item = &$($m)? Expr> {
                self.arguments
                    .$iter()
                    .chain(&$($m)? self.specification.partition)
                    .chain(self.specification.order.$iter().map(|key| &$($m)? key.expression))
                    .chain(
                        self.frame_offsets
                            .$iter()
                            .flatten()
                            .map(|offset| &$($m)? offset.value),
                    )
            }
        }
        impl CaseExpr {
            pub fn $expressions(&$($m)? self) -> impl Iterator<Item = &$($m)? Expr> {
                self.operand
                    .$iter()
                    .chain(self.arms.$iter().flatten())
                    .chain(std::iter::once(&$($m)? self.otherwise))
            }
        }
        impl Expr {
            pub(crate) fn $any(&$($m)? self, mut test: impl FnMut(&$($m)? Self) -> bool) -> bool {
                match self {
                    Self::MatchAgainst { search, .. } => test(search),
                    Self::ElasticMatch {
                        columns,
                        search,
                        options,
                    } => {
                        test(search)
                            || test(options)
                            || columns.$iter().any(|(_, boost)| test(boost))
                    }
                    Self::Quantified { query, .. } => test(query),
                    Self::Arithmetic(expression) => {
                        test(&$($m)? expression.left) || test(&$($m)? expression.right)
                    }
                    Self::Case(case) => case.$expressions().any(test),
                    Self::Bitwise { operands, .. }
                    | Self::Numeric { operands, .. }
                    | Self::Round { operands, .. }
                    | Self::Truncate { operands, .. }
                    | Self::Power { operands, .. }
                    | Self::Logarithm { operands, .. }
                    | Self::IfNull { operands, .. }
                    | Self::Concat { operands, .. }
                    | Self::Call { operands, .. }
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
                    | Self::VectorCall { operands, .. } => operands.$iter().any(test),
                    Self::Negate(value) | Self::Cast { value, .. } | Self::Collate { value, .. }
                    | Self::FromUnixTime { seconds: value, .. } => {
                        test(value)
                    }
                    Self::UnixTimestamp { local, .. } => local.$deref().is_some_and(test),
                    Self::Aggregate(aggregate) => aggregate
                        .arguments
                        .$iter()
                        .chain(aggregate.order.$iter().map(|key| &$($m)? key.expression))
                        .any(test),
                    Self::Window(window) => window.$expressions().any(test),
                    Self::Predicate(predicate) => predicate.$any(test),
                    Self::Row(items) => items.$iter().any(test),
                    _ => false,
                }
            }
        }
        impl Predicate {
            pub fn $any(&$($m)? self, mut test: impl FnMut(&$($m)? Expr) -> bool) -> bool {
                match self {
                    Self::NullTest { operand, .. }
                    | Self::AutoIncrementNullTest { operand, .. }
                    | Self::Not(operand)
                    | Self::Truth(operand)
                    | Self::Exists { query: operand, .. } => test(operand),
                    Self::Compare { left, right, .. } => test(left) || test(right),
                    Self::Like(operands) => operands.$iter().any(test),
                    Self::Logical { operands, .. } => operands.$iter().any(test),
                    Self::Between {
                        subject,
                        lower,
                        upper,
                        ..
                    } => test(subject) || test(lower) || test(upper),
                    Self::Membership {
                        subject, values, ..
                    } => test(subject) || values.$iter().any(test),
                }
            }
        }
    };
}
operands!(any_operand, expressions, iter, as_deref);
operands!(any_operand_mut, expressions_mut, iter_mut, as_deref_mut, mut);

impl Expr {
    pub fn contains_aggregate(&self) -> bool {
        matches!(self, Self::Aggregate(_)) || self.any_operand(Self::contains_aggregate)
    }

    /// SQL inlining can remove unused parameters. This differs from
    /// catalog dependencies, which must include every original argument.
    pub fn depends_on_row(&self) -> bool {
        match self {
            Self::Column(_) => true,
            Self::Call { sql: Some(f), operands, .. } => {
                if let Some(inlined) = f.inline(operands) {
                    return inlined.depends_on_row();
                }
                operands.iter().any(Self::depends_on_row)
            }
            _ => self.any_operand(Self::depends_on_row),
        }
    }

    pub fn references_outer(&self) -> bool {
        matches!(self, Self::OuterColumn { .. }) || self.any_operand(Self::references_outer)
    }

    pub fn references_column(&self, id: super::CatalogColumnId) -> bool {
        match self {
            Self::Column(ColumnRef::Column(var)) => var.catalog_id() == Some(id),
            _ => self.any_operand(|operand| operand.references_column(id)),
        }
    }

    /// Visit the original variables once. Do not recurse into replacements.
    pub fn substitute_columns(&mut self, f: &mut impl FnMut(super::Var, usize) -> Option<Expr>) {
        let replacement = match self {
            Self::Column(ColumnRef::Column(var)) => f(*var, 0),
            Self::OuterColumn { value: ColumnRef::Column(var), levels } => f(*var, *levels),
            _ => {
                self.any_operand_mut(|operand| {
                    operand.substitute_columns(f);
                    false
                });
                None
            }
        };
        if let Some(replacement) = replacement {
            *self = replacement;
        }
    }
}

impl Predicate {
    pub fn substitute_columns(&mut self, f: &mut impl FnMut(super::Var, usize) -> Option<Expr>) {
        self.any_operand_mut(|operand| {
            operand.substitute_columns(f);
            false
        });
    }
}
