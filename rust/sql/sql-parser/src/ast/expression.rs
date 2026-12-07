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

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OdbcAction {
    Expression,
    Date,
    Time,
    Timestamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BinaryNotation {
    None,
    Hex,
    Bit,
}

pub struct ExpressionLiteral<'a> {
    pub kind: LiteralKind,
    pub integer: u64,
    pub text: &'a [u8],
    pub charset: &'a str,
    pub binary_notation: BinaryNotation,
    pub hidden: bool,
    pub concatenated: bool,
    pub first_part_length: usize,
    pub date_unit: &'a str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UnaryOperator {
    Plus,
    Minus,
    LogicalNot,
    BitwiseNot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BinaryOperator {
    Add,
    Subtract,
    Multiply,
    Divide,
    IntegerDivide,
    Modulo,
    BitOr,
    BitAnd,
    BitXor,
    ShiftLeft,
    ShiftRight,
    Concat,
    Equal,
    NullSafeEqual,
    NotEqual,
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
    LogicalAnd,
    LogicalOr,
    LogicalXor,
    Like,
    NotLike,
    Regexp,
    NotRegexp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MembershipSource {
    Expressions,
    Query,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AggregateQuantifier {
    Default,
    All,
    Distinct,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VariableScope {
    Default,
    Global,
    Session,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TypeName {
    TinyInteger,
    SmallInteger,
    MediumInteger,
    Integer,
    BigInteger,
    Float,
    Double,
    Decimal,
    Boolean,
    Char,
    VarChar,
    Binary,
    VarBinary,
    TinyText,
    Text,
    MediumText,
    LongText,
    TinyBlob,
    Blob,
    MediumBlob,
    LongBlob,
    String,
    Date,
    Time,
    DateTime,
    Timestamp,
    Year,
    Json,
    Bit,
    Enum,
    Set,
    Geometry,
    Signed,
    Unsigned,
    Array,
    Vector,
    Map,
    SparseVector,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GeometryType {
    Geometry,
    Point,
    LineString,
    Polygon,
    MultiPoint,
    MultiLineString,
    MultiPolygon,
    GeometryCollection,
}

pub struct TypeSyntax<'a> {
    pub name: TypeName,
    pub spelling: &'a str,
    pub argument_count: usize,
    pub parameters: &'a [Node],
    pub has_length: bool,
    pub length: u64,
    pub has_precision: bool,
    pub precision: u64,
    pub has_scale: bool,
    pub scale: u64,
    pub is_unsigned: bool,
    pub zerofill: bool,
    pub binary: bool,
    pub has_charset: bool,
    pub charset: &'a [u8],
    pub has_collation: bool,
    pub collation: &'a [u8],
    pub geometry: GeometryType,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NullTreatment {
    Unspecified,
    Respect,
    Ignore,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NthOrigin {
    Unspecified,
    First,
    Last,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FrameUnit {
    Rows,
    Range,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FrameBound {
    CurrentRow,
    UnboundedPreceding,
    UnboundedFollowing,
    Preceding,
    Following,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FrameIntervalUnit {
    Absent,
    Microsecond,
    Second,
    Minute,
    Hour,
    Day,
    Week,
    Month,
    Quarter,
    Year,
    SecondMicrosecond,
    MinuteMicrosecond,
    MinuteSecond,
    HourMicrosecond,
    HourSecond,
    HourMinute,
    DayMicrosecond,
    DaySecond,
    DayMinute,
    DayHour,
    YearMonth,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VectorMetric {
    Unspecified,
    Cosine,
    Dot,
    Euclidean,
    Manhattan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FulltextMode {
    Natural,
    NaturalExpansion,
    Boolean,
    Expansion,
    Phrase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JsonResponse {
    Unspecified,
    Error,
    Null,
    Default,
    Empty,
    EmptyArray,
    EmptyObject,
    Dot,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JsonScalars {
    Unspecified,
    Allow,
    Disallow,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JsonWrapper {
    Unspecified,
    Without,
    WithoutArray,
    With,
    WithArray,
    Unconditional,
    Conditional,
    UnconditionalArray,
    ConditionalArray,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum JsonColumnKind {
    Ordinality,
    Exists,
    Value,
    Nested,
}

pub struct JsonOptions {
    pub truncate: bool,
    pub ascii: bool,
    pub pretty: bool,
    pub asis: bool,
    pub multivalue: bool,
    pub scalars: JsonScalars,
    pub wrapper: JsonWrapper,
    pub on_error: JsonResponse,
    pub on_empty: JsonResponse,
    pub on_mismatch: JsonResponse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ParallelPolicy {
    Explicit,
    Manual,
    Automatic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReadConsistency {
    Weak,
    Strong,
    Frozen,
}
