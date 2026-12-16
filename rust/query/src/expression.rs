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

use ::sql_types::cast::{CastSyntax, CastTarget};
use ::sql_types::expression::{
    JsonDocumentFunction, NumericFunction, StringEditFunction, StringIntegerFunction,
    StringLengthKind, TrimFunction,
};
use ::sql_types::query::{FrameBound, FrameIntervalUnit, FrameUnit, FulltextMode};
use ::sql_types::{Oid, SqlType};
use charset::TextCollation;

use super::{ComparisonOperator, Literal, Var, ColumnRef};

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Expr {
    Null,
    Literal(Box<Literal>),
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
        return_type: Option<SqlType>,
        nullable: bool,
        display_width: catalog_types::ColumnWidth,
        inserted_value: bool,
    },
    OuterColumn {
        levels: usize,
        value: ColumnRef,
    },
    OuterOutput {
        levels: usize,
        index: super::OutputOrdinal,
        return_type: Option<SqlType>,
        nullable: bool,
        display_width: catalog_types::ColumnWidth,
    },
    Subquery {
        index: usize,
        width: usize,
        return_type: Option<SqlType>,
        nullable: bool,
        display_width: catalog_types::ColumnWidth,
        set: bool,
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
    Numeric {
        function: NumericFunction,
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        return_type: Option<SqlType>,
        nullable: bool,
        precision: i16,
    },
    Round {
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        return_type: Option<SqlType>,
        nullable: bool,
        precision: i16,
    },
    Truncate {
        operands: Box<[Expr]>,
        return_type: Option<SqlType>,
        nullable: bool,
        precision: i16,
    },
    Power {
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        return_type: Option<SqlType>,
        nullable: bool,
        precision: i16,
    },
    Logarithm {
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        return_type: Option<SqlType>,
        nullable: bool,
        precision: i16,
    },
    StringEdit {
        function: StringEditFunction,
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        return_type: Option<SqlType>,
        nullable: bool,
        length: i32,
    },
    #[serde(skip)]
    Trim {
        function: TrimFunction,
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        return_type: Option<SqlType>,
        nullable: bool,
        length: i32,
    },
    StringLength {
        kind: StringLengthKind,
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        return_type: Option<SqlType>,
        nullable: bool,
        precision: i16,
    },
    #[serde(skip)]
    StringInteger {
        function: StringIntegerFunction,
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        return_type: Option<SqlType>,
        nullable: bool,
        precision: i16,
    },
    #[serde(skip)]
    JsonDocument {
        function: JsonDocumentFunction,
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        output: CastOutput,
    },
    CaseConversion {
        uppercase: bool,
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        return_type: Option<SqlType>,
        nullable: bool,
        length: i32,
    },
    Concat {
        syntax: ConcatSyntax<Box<[u8]>>,
        operands: Box<[Expr]>,
        return_type: Option<SqlType>,
        nullable: bool,
        length: i32,
    },
    IfNull {
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        return_type: Option<SqlType>,
        nullable: bool,
        display_width: catalog_types::ColumnWidth,
    },
    Coalesce {
        operands: Box<[Expr]>,
        return_type: Option<SqlType>,
        nullable: bool,
        display_width: catalog_types::ColumnWidth,
    },
    NullIf {
        name: Box<[u8]>,
        operands: Box<[Expr]>,
        return_type: Option<SqlType>,
        nullable: bool,
        display_width: catalog_types::ColumnWidth,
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
    Bitwise {
        operator: BitwiseOperator,
        operands: Box<[Expr]>,
        return_type: Option<SqlType>,
        nullable: bool,
    },
    Call {
        function: crate::Function,
        operands: Box<[Expr]>,
        return_type: SqlType,
        nullable: bool,
    },
    #[serde(skip)]
    Cast {
        value: Box<Expr>,
        output: CastOutput,
    },
    Collate {
        value: Box<Expr>,
        target: CollationTarget,
    },
    Case(Box<CaseExpr>),
    Aggregate(Box<Aggregate>),
    Window(Box<Window>),
    Predicate(Box<Predicate>),
    Row(Vec<Expr>),
    OutputRef {
        index: super::OutputOrdinal,
        return_type: Option<SqlType>,
        nullable: bool,
        display_width: catalog_types::ColumnWidth,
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
    pub sql_type: Option<SqlType>,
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
    pub fn reference(&self, index: super::OutputOrdinal) -> Expr {
        Expr::OutputRef {
            index,
            return_type: self.sql_type.clone().or_else(|| self.expression.operand_type().cloned()),
            nullable: self.expression.nullable(),
            display_width: self.expression.width(),
        }
    }

    pub fn source_relation(&self) -> Option<super::RelationIndex> {
        match &self.expression {
            Expr::Column(ColumnRef::Column(column)) => Some(column.relation),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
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

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Aggregate {
    pub function: super::BoundFunction<AggregateFunction>,
    pub distinct: bool,
    pub arguments: Vec<Expr>,
    pub order: Vec<SortKey>,
    pub return_type: Option<SqlType>,
    pub nullable: bool,
    pub display_width: catalog_types::ColumnWidth,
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
    pub return_type: Option<SqlType>,
    pub nullable: bool,
    pub precision: i16,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CaseExpr {
    pub operand: Option<Expr>,
    pub arms: Vec<[Expr; 2]>,
    pub otherwise: Expr,
    pub return_type: Option<SqlType>,
    pub nullable: bool,
    pub display_width: catalog_types::ColumnWidth,
}

#[derive(Clone, PartialEq)]
pub enum BoundParameter {
    Prepare {
        index: usize,
        sql_type: Option<SqlType>,
    },
    Value {
        index: usize,
        parameter_type: SqlType,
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

pub use ::sql_types::postgres::Comparison;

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
        operator: ComparisonOperator,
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
        operators: [ComparisonOperator; 2],
        negated: bool,
    },
    Membership {
        subject: Expr,
        values: Vec<Expr>,
        comparison_type: ComparisonType,
        operator: ComparisonOperator,
        negated: bool,
    },
    Exists {
        query: Expr,
        negated: bool,
    },
    Truth(Expr),
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum CollationTarget {
    Known(SqlType),
    /// File variables do not have an input declaration until import.
    Deferred(charset::TextCollation),
}

#[derive(Clone, PartialEq)]
pub enum CastOutput {
    Known {
        target: CastTarget,
        return_type: SqlType,
        nullable: bool,
        width: catalog_types::ColumnWidth,
    },
    Deferred {
        syntax: CastSyntax,
        collation: Option<TextCollation>,
    },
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
    pub function: super::BoundFunction<WindowFunction>,
    pub arguments: Vec<Expr>,
    pub distinct: bool,
    pub return_type: Option<SqlType>,
    pub nullable: bool,
    pub display_width: catalog_types::ColumnWidth,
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
    pub fn collation(&self) -> Option<TextCollation> {
        match self {
            Self::Known { return_type, .. } => return_type.collation(),
            Self::Deferred { collation, .. } => *collation,
        }
    }
}

impl Window {
    pub fn expressions(&self) -> impl Iterator<Item = &Expr> {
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

/// Priority of an operand's collation when an expression combines text.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd, Hash)]
#[repr(u8)]
pub enum CollationCoercibility {
    Explicit = 0,
    None = 1,
    Implicit = 2,
    SystemConstant = 3,
    Coercible = 4,
    Numeric = 5,
    Ignorable = 6,
    Invalid = 7,
}

impl TryFrom<u8> for CollationCoercibility {
    type Error = ();

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Ok(match value {
            0 => Self::Explicit,
            1 => Self::None,
            2 => Self::Implicit,
            3 => Self::SystemConstant,
            4 => Self::Coercible,
            5 => Self::Numeric,
            6 => Self::Ignorable,
            7 => Self::Invalid,
            _ => return Err(()),
        })
    }
}

fn result_text_coercibility<'a>(
    values: impl Iterator<Item = &'a Expr>,
) -> CollationCoercibility {
    values
        .filter(|value| {
            value
                .operand_type()
                .is_some_and(|column_type| column_type.is_varchar() || column_type.is_char())
        })
        .map(Expr::collation_coercibility)
        .min()
        .unwrap_or(CollationCoercibility::Implicit)
}

impl Expr {
    pub fn is_null_literal(&self) -> bool {
        matches!(self, Self::Null)
            || matches!(self, Self::Parameter(BoundParameter::Value { parameter_type, .. })
                if *parameter_type == SqlType::NULL)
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
            | Self::Call { operands, .. }
            | Self::CaseConversion { operands, .. }
            | Self::StringLength { operands, .. }
            | Self::StringInteger { operands, .. }
            | Self::Trim { operands, .. }
            | Self::StringEdit { operands, .. }
            | Self::JsonDocument { operands, .. }
            | Self::Coalesce { operands, .. }
            | Self::NullIf { operands, .. } => operands.iter().any(Self::uses_parameter),
            Self::Negate(value) | Self::Cast { value, .. } | Self::Collate { value, .. } => {
                value.uses_parameter()
            }
            Self::Aggregate(aggregate) => aggregate
                .arguments
                .iter()
                .chain(aggregate.order.iter().map(|key| &key.expression))
                .any(Expr::uses_parameter),
            Self::Window(window) => window.expressions().any(Expr::uses_parameter),
            Self::Predicate(predicate) => predicate.uses_parameter(),
            Self::Row(items) => items.iter().any(Expr::uses_parameter),
            _ => false,
        }
    }

    /// Return the declaration of an already resolved scalar. Use
    /// try_return_type during binding, including for row-valued expressions.
    pub fn return_type(&self) -> &SqlType {
        self.try_return_type().expect("resolved scalar")
    }

    /// A parameter replacing an integer token must select the same overload.
    pub fn signed_integer_type(value: i64) -> &'static SqlType {
        static I32: SqlType = Oid::INT4.sql_type();
        static I64: SqlType = Oid::INT8.sql_type();
        if i32::try_from(value).is_ok() { &I32 } else { &I64 }
    }

    /// SQL NULL has a declaration. Only an unresolved result, an unbound
    /// parameter or a non-scalar expression lacks one.
    pub fn try_return_type(&self) -> Option<&SqlType> {
        static NULL: SqlType = SqlType::NULL;
        static BOOL: SqlType = Oid::BOOL.sql_type();
        static I64: SqlType = Oid::INT8.sql_type();
        static NUMERIC: SqlType = Oid::NUMERIC.sql_type();
        static F64: SqlType = Oid::FLOAT8.sql_type();
        Some(match self {
            Self::Null => &NULL,
            Self::Parameter(BoundParameter::Value { parameter_type, .. }) => parameter_type,
            Self::Parameter(BoundParameter::Prepare { sql_type, .. }) => sql_type.as_ref()?,
            Self::UserVariable(_) | Self::Quantified { .. } | Self::Row(_) => return None,
            Self::Boolean(_) | Self::Predicate(_) => &BOOL,
            Self::Column(value) | Self::OuterColumn { value, .. } => {
                &value.descriptor().sql_type
            }
            Self::InsertedValue(column) => &column.column_type.sql_type,
            Self::DefaultColumn(column) => column.try_return_type()?,
            Self::SignedInteger { value, .. } => Self::signed_integer_type(*value),
            // Integer tokens outside BIGINT use PostgreSQL NUMERIC.
            Self::UnsignedInteger { .. } => &NUMERIC,
            Self::Negate(operand) => match operand.as_ref() {
                Self::UnsignedInteger { value, .. } if *value == i64::MIN.unsigned_abs() => &I64,
                _ => operand
                    .try_return_type()
                    .filter(|input| input.is_numeric())
                    .unwrap_or(&I64),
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
            Self::Call { return_type, .. } => return_type,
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
            | Self::OutputRef { return_type, .. } => return_type.as_ref()?,
            Self::Arithmetic(arithmetic) => arithmetic.return_type.as_ref()?,
            Self::Case(case) => case.return_type.as_ref()?,
            Self::Aggregate(aggregate) => aggregate.return_type.as_ref()?,
            Self::Window(window) => window.return_type.as_ref()?,
        })
    }

    /// Build a slot only after its type is known. A prepared parameter
    /// can reserve a nullable slot before it has a concrete value.
    pub fn projection_column(&self) -> Option<::sql_types::ColumnDesc> {
        let declaration = self.try_return_type()?;
        Some(::sql_types::ColumnDesc::new(
            declaration.clone(),
            self.nullable(),
        ))
    }

    pub fn nullable(&self) -> bool {
        match self {
            Self::Call { nullable, .. } => *nullable,
            Self::Column(value) | Self::OuterColumn { value, .. } => value.descriptor().nullable,
            Self::InsertedValue(value) => value.column_type.nullable,
            Self::DefaultColumn(value) | Self::Negate(value) => value.nullable(),
            Self::SignedInteger { .. }
            | Self::UnsignedInteger { .. }
            | Self::Literal(_)
            | Self::Boolean(_) => false,
            Self::Parameter(BoundParameter::Value { parameter_type, .. }) => {
                parameter_type.is_null()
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
            | Self::OutputRef { nullable, .. } => *nullable,
            Self::Arithmetic(arithmetic) => arithmetic.nullable,
            Self::Case(case) => case.nullable,
            Self::Aggregate(aggregate) => aggregate.nullable,
            Self::Window(window) => window.nullable,
            _ => true,
        }
    }

    pub fn width(&self) -> catalog_types::ColumnWidth {
        use catalog_types::ColumnWidth;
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
            | Self::OutputRef { display_width, .. } => *display_width,
            _ => ColumnWidth::Default,
        }
    }

    /// Types eligible for implicit coercion. A bare NULL contributes no
    /// constraint. Unary minus is handled by rules that support signed input.
    pub fn operand_type(&self) -> Option<&SqlType> {
        if matches!(self, Self::Negate(_)) {
            return None;
        }
        self.try_return_type()
            .filter(|declaration| !declaration.is_null())
    }

    pub fn precision(&self) -> i16 {
        self.width().precision(self.return_type())
    }

    pub fn length(&self) -> i32 {
        self.width().length(self.return_type())
    }
}

impl Predicate {
    pub fn any_operand(&self, mut test: impl FnMut(&Expr) -> bool) -> bool {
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
        self.any_operand(Expr::uses_parameter)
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
                    operator: ComparisonOperator::Native(Comparison::NullSafeEq),
                    ..
                }
        ) && self.any_operand(Expr::nullable)
    }
}

impl CaseExpr {
    pub fn expressions(&self) -> impl Iterator<Item = &Expr> {
        self.operand
            .iter()
            .chain(self.arms.iter().flatten())
            .chain(std::iter::once(&self.otherwise))
    }
}
