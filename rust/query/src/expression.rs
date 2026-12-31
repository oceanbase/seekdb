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

use ::sql_types::query::{FrameBound, FrameIntervalUnit, FrameUnit, FulltextMode};
use ::sql_types::{Oid, SqlType};
use charset::TextCollation;

use super::{ComparisonOperator, Literal, Var, ColumnRef};

#[derive(Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum SubqueryKind {
    Scalar,
    Set,
    Array,
}

// Keep these two recursive operations out of line. With the standard
// derives, release builds emitted many copies across codegen units.
// The declarations below remain the single source for all fields.
macro_rules! expression_enum {
    (pub enum $name:ident {
        $(
            $(#[$attr:meta])*
            $variant:ident $(($payload:ty))? $({
                $($(#[$field_attr:meta])* $field:ident: $ty:ty),+ $(,)?
            })?
        ),+ $(,)?
    }) => {
        #[derive(serde::Serialize, serde::Deserialize)]
        pub enum $name {
            $(
                $(#[$attr])*
                $variant $(($payload))? $({
                    $($(#[$field_attr])* $field: $ty),+
                })?,
            )+
        }

        // Give each unnamed payload a binding for the match arms.
        expression_enum!(@ops $name {
            $($variant $((value: $payload))? $({ $($field),+ })?),+
        });
    };

    (@ops $name:ident {
        $($variant:ident $(($value:ident: $payload:ty))? $({ $($field:ident),+ })?),+
    }) => {
        impl Clone for $name {
            #[inline(never)]
            fn clone(&self) -> Self {
                match self {
                    $(Self::$variant $(($value))? $({ $($field),+ })? =>
                        Self::$variant $((Clone::clone($value)))? $({ $($field: Clone::clone($field)),+ })?,)+
                }
            }
        }

        impl PartialEq for $name {
            #[inline(never)]
            fn eq(&self, other: &Self) -> bool {
                match self {
                    $(Self::$variant $(($value))? $({ $($field),+ })? => {
                        let fields = &($($value,)? $($($field,)+)?);
                        let Self::$variant $(($value))? $({ $($field),+ })? = other else {
                            return false;
                        };
                        fields == &($($value,)? $($($field,)+)?)
                    },)+
                }
            }
        }
    };
}

expression_enum! {
    pub enum Expr {
        Null,
        Literal(Box<Literal>),
        StatementTimestamp {
            keyword: bool,
            explicit_precision: bool,
            utc: bool,
            with_zone: bool,
            precision: sql_types::FractionalSecondsPrecision,
        },
        #[serde(skip)]
        UserVariable(Vec<u8>),
        Boolean(bool),
        Parameter(BoundParameter),
        Column(ColumnRef),
        #[serde(skip)]
        InsertedValue(Var),
        #[serde(skip)]
        DefaultColumn(Box<Expr>),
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
        ConvertCharset {
            value: Box<Expr>,
            return_type: SqlType,
        },
        Coalesce {
            operands: Box<[Expr]>,
            return_type: SqlType,
            nullable: bool,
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
        Call {
            function: crate::Function,
            #[serde(skip)]
            sql: Option<std::sync::Arc<crate::SqlFunction>>,
            operands: Box<[Expr]>,
            return_type: SqlType,
            nullable: bool,
        },
        Collate {
            value: Box<Expr>,
            target: SqlType,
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
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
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

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Aggregate {
    /// User aggregate owning the ordered-set implementation, when distinct
    /// from the built-in function that implements its transition and final.
    pub ordered_alias: Option<sql_types::Oid>,
    pub filter: Option<Expr>,
    /// GROUPING is SQL syntax and has no pg_proc entry.
    #[serde(deserialize_with = "crate::function::decode_aggregate")]
    pub function: Option<super::ProcedureRef>,
    pub distinct: bool,
    pub arguments: Vec<Expr>,
    pub order: Vec<SortKey>,
    pub return_type: Option<SqlType>,
    pub nullable: bool,
    pub display_width: catalog_types::ColumnWidth,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CaseExpr {
    pub operand: Option<Expr>,
    /// One resolved equality operator per WHEN in a simple CASE.
    /// Searched CASE conditions are already predicates.
    pub comparisons: Vec<crate::SubjectComparison>,
    pub arms: Vec<[Expr; 2]>,
    pub otherwise: Expr,
    pub return_type: Option<SqlType>,
    pub nullable: bool,
    pub display_width: catalog_types::ColumnWidth,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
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

#[derive(Clone)]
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

expression_enum! {
    pub enum Predicate {
        NullTest {
            operand: Expr,
            negated: bool,
            /// None for scalars. Both a zero-field row and one NULL field print as ().
            row_width: Option<usize>,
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
        Like { operands: [Expr; 3], insensitive: bool },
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
            /// Inclusive >= and <= form a conjunction. NOT BETWEEN selects
            /// strict < and > separately and combines them with OR.
            operators: [crate::SubjectComparison; 2],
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
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct SortKey {
    #[serde(default)]
    pub comparison: ::sql_types::query::SortComparison,
    pub expression: Expr,
    pub descending: bool,
    pub nulls_first: bool,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct Limit {
    pub with_ties: bool,
    pub count: Option<LimitValue>,
    pub offset: Option<LimitValue>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct LimitValue {
    pub expression: Expr,
    pub cast_signed: bool,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Window {
    /// OVER can invoke either an aggregate or a dedicated window function.
    pub aggregate: bool,
    /// An internal WINDOW alias retains its own catalog dependencies.
    #[serde(default,skip_serializing_if="Option::is_none")]
    pub alias: Option<sql_types::Oid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<Box<Expr>>,
    #[serde(deserialize_with = "crate::function::decode_window")]
    pub function: super::ProcedureRef,
    pub arguments: Vec<Expr>,
    pub return_type: Option<SqlType>,
    pub nullable: bool,
    pub display_width: catalog_types::ColumnWidth,
    pub specification: WindowSpec,
    pub frame: Frame,
    pub frame_offsets: [Option<Box<BoundFrameOffset>>; 2],
    pub frame_written: bool,
    /// Direct OVER name references retain their spelling for stored views.
    pub reference: Option<Vec<u8>>,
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
    pub exclusion: ::sql_types::query::FrameExclusion,
    pub unit: FrameUnit,
    pub start: FrameBound,
    pub end: FrameBound,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BoundFrameOffset {
    pub implicit_cast: bool,
    pub value: Expr,
    pub interval_unit: Option<Box<BoundIntervalUnit>>,
}

#[derive(Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct BoundIntervalUnit {
    pub unit: FrameIntervalUnit,
    pub spelling: Vec<u8>,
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
            // A collatable call inherits the strength of an explicit COLLATE
            // from its arguments, including calls introduced by the grammar.
            Self::Call { return_type, operands, .. }
                if return_type.collation_oid() != Oid::INVALID
                && operands.iter().any(|arg| arg.collation_coercibility() == Explicit) => Explicit,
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
        matches!(self, Self::Parameter(_) | Self::Subquery { .. })
            || self.any_child(Self::uses_parameter)
    }

    /// Classify the whole tree, including calls beneath casts, predicates
    /// and CASE arms. The catalog has already selected each procedure.
    pub fn exceeds_volatility(&self, limit: sql_types::postgres::routines::Volatility) -> bool {
        use sql_types::postgres::routines::Volatility;

        let local = match self {
            // The operator and implicit subject coercions are not expression children.
            Self::Case(case) => case.comparisons.iter().map(|c| c.volatility()).max().unwrap_or_default(),
            Self::Predicate(predicate) => predicate.comparison_volatility(),
            Self::Call { function: crate::Function::Cast | crate::Function::AssignmentCast | crate::Function::CatalogCast { .. }, operands, return_type, .. }
                if matches!((operands.first().and_then(Self::try_return_type).and_then(|ty| ty.builtin()), return_type.builtin()),
                    (Some(Oid::TIMESTAMPTZ), Some(Oid::TIMESTAMP)) |
                    (Some(Oid::REGCLASS), Some(Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR)) | (Some(Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR), Some(Oid::REGCLASS))) =>
                Volatility::Stable,
            Self::Call { function: crate::Function::Procedure(proc), operands, .. }
                if immutable_concat(proc.oid, operands) => Volatility::Immutable,
            Self::Call { sql: Some(f), operands, .. } => {
                if let Some(inlined) = f.inline(operands) {
                    return inlined.exceeds_volatility(limit);
                }
                f.volatility
            }
            Self::Call { function, .. } => function.volatility(),
            Self::StatementTimestamp { .. } => Volatility::Stable,
            _ => Volatility::Immutable,
        };
        local > limit || self.any_child(|operand| operand.exceeds_volatility(limit))
    }

    pub fn is_volatile(&self) -> bool {
        self.exceeds_volatility(sql_types::postgres::routines::Volatility::Stable)
    }

    /// Detect casts whose output or parsing depends on mutable session GUCs
    /// (DateStyle, TimeZone, IntervalStyle, bytea_output, search_path).
    pub fn has_setting_sensitive_cast(&self) -> bool {
        if let Self::Call {
            function:
                crate::Function::Cast
                | crate::Function::AssignmentCast
                | crate::Function::CatalogCast { .. },
            operands,
            return_type,
            ..
        } = self
        {
            let source = operands
                .first()
                .and_then(Self::try_return_type)
                .and_then(|ty| ty.base_type().builtin());
            let target = return_type.base_type().builtin();
            let is_text = |oid: Oid| {
                matches!(
                    oid,
                    Oid::TEXT | Oid::VARCHAR | Oid::BPCHAR | Oid::NAME | Oid::CSTRING
                )
            };
            let is_setting_type = |oid: Oid| {
                matches!(
                    oid,
                    Oid::DATE
                        | Oid::TIMESTAMP
                        | Oid::TIMESTAMPTZ
                        | Oid::INTERVAL
                        | Oid::BYTEA
                        | Oid::MONEY
                        | Oid::DATE_ARRAY
                        | Oid::TIMESTAMP_ARRAY
                        | Oid::TIMESTAMPTZ_ARRAY
                        | Oid::INTERVAL_ARRAY
                        | Oid::BYTEA_ARRAY
                        | Oid::REGCLASS
                        | Oid::REGPROC
                        | Oid::REGPROCEDURE
                        | Oid::REGOPER
                        | Oid::REGOPERATOR
                        | Oid::REGTYPE
                        | Oid::REGNAMESPACE
                        | Oid::REGROLE
                        | Oid::REGCONFIG
                        | Oid::REGDICTIONARY
                        | Oid::REGCOLLATION
                        | Oid::REGDATABASE
                )
            };
            if let (Some(src), Some(dst)) = (source, target) {
                if (is_text(src) && is_setting_type(dst))
                    || (is_setting_type(src) && is_text(dst))
                    || matches!(
                        (src, dst),
                        (Oid::TIMESTAMPTZ, Oid::TIMESTAMP | Oid::DATE | Oid::TIME | Oid::TIME_WITH_TIME_ZONE)
                            | (Oid::TIMESTAMP | Oid::DATE | Oid::TIME, Oid::TIMESTAMPTZ)
                    )
                {
                    return true;
                }
            }
        }
        self.any_child(Self::has_setting_sensitive_cast)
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
        static TS: SqlType = Oid::TIMESTAMP.sql_type();
        static TSTZ: SqlType = Oid::TIMESTAMPTZ.sql_type();
        static NULL: SqlType = SqlType::NULL;
        static BOOL: SqlType = Oid::BOOL.sql_type();
        static NUMERIC: SqlType = Oid::NUMERIC.sql_type();
        static F64: SqlType = Oid::FLOAT8.sql_type();
        Some(match self {
            Self::Null => &NULL,
            Self::StatementTimestamp { with_zone, explicit_precision, precision, .. } => {
                // Derive the declaration from the stored SQL syntax without
                // changing the serialized representation of views.
                if *explicit_precision {
                    type Types = [SqlType; sql_types::FractionalSecondsPrecision::MAX as usize + 1];
                    static TS_TYPES: std::sync::OnceLock<Types> = std::sync::OnceLock::new();
                    static TSTZ_TYPES: std::sync::OnceLock<Types> = std::sync::OnceLock::new();
                    let (types, oid) = if *with_zone { (&TSTZ_TYPES, Oid::TIMESTAMPTZ) }
                        else { (&TS_TYPES, Oid::TIMESTAMP) };
                    let types = types.get_or_init(|| std::array::from_fn(|p|
                        SqlType::from_catalog(oid, p as i32, Oid::INVALID).expect("valid timestamp precision")));
                    &types[usize::from(precision.digits())]
                } else if *with_zone { &TSTZ } else { &TS }
            },
            Self::Parameter(BoundParameter::Value { parameter_type, .. }) => parameter_type,
            Self::Parameter(BoundParameter::Prepare { sql_type, .. }) => sql_type.as_ref()?,
            Self::UserVariable(_) | Self::Quantified { .. } | Self::Row(_) => return None,
            Self::Boolean(_) | Self::Predicate(_) => &BOOL,
            Self::Column(value) | Self::OuterColumn { value, .. } => {
                &value.descriptor().sql_type
            }
            Self::DefaultColumn(column) => column.try_return_type()?,
            Self::InsertedValue(column) => &column.column_type.sql_type,
            Self::SignedInteger { value, .. } => Self::signed_integer_type(*value),
            // Integer tokens outside BIGINT use PostgreSQL NUMERIC.
            Self::UnsignedInteger { .. } => &NUMERIC,
            Self::Collate { target, .. } => target,
            Self::MatchAgainst { .. } | Self::ElasticMatch { .. } | Self::MatchScore => &F64,
            Self::Literal(literal) => &literal.return_type,
            Self::Call { return_type, .. }
            | Self::Coalesce { return_type, .. }
            | Self::ConvertCharset { return_type, .. } => return_type,
            Self::InsertSelectColumn { return_type, .. }
            | Self::OuterOutput { return_type, .. }
            | Self::Subquery { return_type, .. }
            | Self::OutputRef { return_type, .. } => return_type.as_ref()?,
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
            Self::DefaultColumn(value) => value.nullable(),
            Self::InsertedValue(value) => value.column_type.nullable,
            // An invalid input sequence produces NULL even for a non-null argument.
            Self::ConvertCharset { .. } => true,
            Self::SignedInteger { .. }
            | Self::UnsignedInteger { .. }
            | Self::Literal(_)
            | Self::Boolean(_) => false,
            Self::Parameter(BoundParameter::Value { parameter_type, .. }) => {
                parameter_type.is_null()
            }
            Self::Predicate(p) => p.nullable(),
            Self::InsertSelectColumn { nullable, .. }
            | Self::OuterOutput { nullable, .. }
            | Self::Subquery { nullable, .. }
            | Self::Coalesce { nullable, .. }
            | Self::OutputRef { nullable, .. } => *nullable,
            Self::Case(case) => case.nullable,
            Self::Aggregate(aggregate) => aggregate.nullable,
            Self::Window(window) => window.nullable,
            _ => true,
        }
    }

    pub const BOOLEAN_WIDTH: catalog_types::ColumnWidth =
        catalog_types::ColumnWidth::Numeric { precision: 1, length: 1 };

    pub fn width(&self) -> catalog_types::ColumnWidth {
        use catalog_types::ColumnWidth;
        match self {
            Self::Column(column) | Self::OuterColumn { value: column, .. } => column.width(),
            Self::DefaultColumn(column) => column.width(),
            Self::InsertedValue(column) => column.width,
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
            Self::Predicate(_) | Self::Boolean(_) => Self::BOOLEAN_WIDTH,
            Self::Case(case) => case.display_width,
            Self::Window(window) => window.display_width,
            Self::Aggregate(aggregate) => aggregate.display_width,
            Self::InsertSelectColumn { display_width, .. }
            | Self::OuterOutput { display_width, .. }
            | Self::Subquery { display_width, .. }
            | Self::OutputRef { display_width, .. } => *display_width,
            _ => ColumnWidth::Default,
        }
    }

    /// Types eligible for implicit coercion. A bare NULL contributes no
    /// constraint.
    pub fn operand_type(&self) -> Option<&SqlType> {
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
    pub fn uses_parameter(&self) -> bool {
        self.any_child(Expr::uses_parameter)
    }

    pub fn nullable(&self) -> bool {
        if let Self::Like { operands: [subject, pattern, _], .. } = self {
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
                    operator: ComparisonOperator::Native(Comparison::NullSafeEq) | ComparisonOperator::BooleanTest,
                    ..
                }
        ) && self.any_child(Expr::nullable)
    }
}

impl Expr {
    /// Visit only local columns that must be supplied by a functional dependency.
    /// Aggregate arguments and whole grouping expressions are evaluated before grouping.
    pub fn try_for_each_ungrouped<E>(
        &self,
        keys: &[&Expr],
        check: &mut impl FnMut(&Var) -> Result<(), E>,
    ) -> Result<(), E> {
        match self {
            Self::Aggregate(a) if a.function.and_then(|f| sql_types::postgres::builtins::procedure::ordered_set(f.oid)).is_some() =>
                a.arguments.iter().try_for_each(|arg| arg.try_for_each_ungrouped(keys, check)),
            Self::Aggregate(_) | Self::Subquery { .. } | Self::OutputRef { .. } => Ok(()),
            _ if keys.contains(&self) => Ok(()),
            Self::Column(ColumnRef::Column(column)) => check(column),
            _ => self.try_for_each_child(|child| child.try_for_each_ungrouped(keys, check)),
        }
    }

    /// Visit the values consumed by an expression above aggregation. Stop
    /// at an aggregate or grouping key: its operands use the pre-group row.
    pub fn visit_group_inputs(&self, keys: &[Expr], visit: &mut dyn FnMut(&Expr)) {
        if matches!(self, Self::Aggregate(_) | Self::Subquery { .. }) || keys.contains(self) {
            visit(self);
        } else {
            self.any_child(|child| {
                child.visit_group_inputs(keys, visit);
                false
            });
        }
    }

    pub fn contains_window(&self) -> bool {
        matches!(self, Self::Window(_)) || self.any_child(Self::contains_window)
    }

    /// A window reads ordinary row values. Scalar expressions around the
    /// window run after the partition results have been filled in.
    pub fn visit_window_inputs(&self, visit: &mut dyn FnMut(&Expr)) {
        if matches!(self, Self::Window(_))
            || (!self.contains_window() && !self.contains_set_returning_call())
        {
            visit(self);
        } else {
            self.any_child(|child| {
                child.visit_window_inputs(visit);
                false
            });
        }
    }

    pub fn contains_aggregate(&self) -> bool {
        matches!(self, Self::Aggregate(_)) || self.any_child(Self::contains_aggregate)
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
            _ => self.any_child(Self::depends_on_row),
        }
    }

    pub fn references_outer(&self) -> bool {
        self.references_beyond(0)
    }

    pub fn references_beyond(&self, depth: usize) -> bool {
        matches!(self, Self::OuterColumn { levels, .. } | Self::OuterOutput { levels, .. } if *levels > depth)
            || self.any_child(|child| child.references_beyond(depth))
    }

    /// Whole-row references depend on the relation's row type. Only an
    /// explicit reference to a virtual attribute disallows an index.
    pub fn explicitly_references_column(&self, id: super::CatalogColumnId) -> bool {
        match self {
            Self::Column(ColumnRef::Column(var)) => var.catalog_id() == Some(id),
            Self::Call { function: crate::Function::WholeRow(..), .. } => false,
            _ => self.any_child(|operand| operand.explicitly_references_column(id)),
        }
    }

    pub fn references_column(&self, id: super::CatalogColumnId) -> bool {
        match self {
            Self::Column(ColumnRef::Column(var)) => var.catalog_id() == Some(id),
            _ => self.any_child(|operand| operand.references_column(id)),
        }
    }

    /// Visit the original variables once. Do not recurse into replacements.
    pub fn substitute_columns(&mut self, f: &mut dyn FnMut(super::Var, usize) -> Option<Expr>) {
        let replacement = match self {
            Self::Column(ColumnRef::Column(var)) => f(var.clone(), 0),
            Self::OuterColumn { value: ColumnRef::Column(var), levels } => f(var.clone(), *levels),
            _ => {
                self.for_each_child_mut(|operand| operand.substitute_columns(f));
                None
            }
        };
        if let Some(replacement) = replacement {
            *self = replacement;
        }
    }
}

impl Predicate {
    pub fn substitute_columns(&mut self, f: &mut dyn FnMut(super::Var, usize) -> Option<Expr>) {
        self.for_each_child_mut(|operand| operand.substitute_columns(f));
    }
}

// The polymorphic concatenation operators convert one operand to text.
// Integer output is independent of session settings, unlike date output.
// The enclosing walk still checks both input expressions for volatility.
fn immutable_concat(oid: Oid, operands: &[Expr]) -> bool {
    use sql_types::postgres::builtins::procedure;
    let value = match (oid, operands) {
        (procedure::TEXTANYCAT, [_, value]) | (procedure::ANYTEXTCAT, [value, _]) => value,
        _ => return false,
    };
    let Expr::Call { function: crate::Function::AssignmentCast, operands, .. } = value else {
        return false;
    };
    matches!(operands.first().and_then(Expr::try_return_type).and_then(|ty| ty.builtin()),
        Some(Oid::INT2 | Oid::INT4 | Oid::INT8))
}
