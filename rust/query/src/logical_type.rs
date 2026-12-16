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

//! SQL result identity is determined from bound operands and declarations.
//! A runtime value or its slot layout cannot identify a PostgreSQL type.

use crate::{AggregateFunction, ColumnRef, Expr, BoundParameter, LiteralForm};
use sql_types::expression::NumericFunction;
use sql_types::postgres::{Builtin, TypeRef};

impl ColumnRef {
    pub fn logical_type(self) -> Option<TypeRef> {
        match self {
            Self::Column(column) => column.logical_type,
            Self::Coalesced { logical_type, .. } => logical_type,
        }
    }
}

impl Expr {
    pub fn logical_type(&self) -> Option<TypeRef> {
        use Builtin::*;
        let ty = match self {
            Self::Call { result, .. } => return Some(*result),
            Self::Column(column) | Self::OuterColumn { value: column, .. } => {
                return column.logical_type()
            }
            Self::InsertedValue(column) => return column.logical_type,
            Self::DefaultColumn(expr) => return expr.logical_type(),
            Self::Subquery { logical_type, .. } => return *logical_type,
            Self::Parameter(BoundParameter::Prepare { logical_type, .. }) => return *logical_type,
            Self::StatementTimestamp { with_zone: true, .. } => TimestampTz,
            Self::StatementTimestamp { .. } => Timestamp,
            Self::TemporalLiteral(literal) => match literal.kind {
                crate::TemporalKind::Date => Date,
                crate::TemporalKind::DateTime => Timestamp,
                _ => return None,
            },
            Self::ArrayCall { function: crate::ArrayFunction::ElementAt, operands, .. } => operands.first()?.logical_type()?.builtin()?.array_element()?,
            Self::ArrayCall { function: crate::ArrayFunction::Membership, .. } => Bool,
            Self::Boolean(_) | Self::Predicate(_) => Bool,
            Self::SignedInteger { value, .. } if i32::try_from(*value).is_ok() => Int4,
            Self::SignedInteger { .. } => Int8,
            Self::UnsignedInteger { .. } => Numeric,
            Self::Literal(literal) => match literal.form {
                LiteralForm::Text => Text,
                LiteralForm::Hex => Bytea,
                LiteralForm::Decimal => Numeric,
                LiteralForm::Double => Float8,
            },
            Self::Arithmetic(expr) => {
                return common(expr.left.logical_type(), expr.right.logical_type());
            }
            Self::Negate(value) => return value.logical_type(),
            Self::Numeric {
                function: NumericFunction::Abs,
                operands,
                ..
            } => return operands.first()?.logical_type(),
            Self::Round { .. } | Self::UnixTimestamp { decimal: Some(_), .. } => Numeric,
            Self::UnixTimestamp { decimal: None, .. } => Int8,
            Self::StringLength { .. } => Int4,
            Self::StringEdit { .. } | Self::Concat { .. } => Text,
            Self::Collate { value, .. } => return value.logical_type(),
            Self::Aggregate(agg) => match agg.function {
                AggregateFunction::Min | AggregateFunction::Max => return agg.arguments.first()?.logical_type(),
                AggregateFunction::Count => Int8,
                AggregateFunction::ArrayAgg => agg.arguments.first()?.logical_type()?.builtin()?.array_type()?,
                AggregateFunction::StringAgg => Text,
                AggregateFunction::Sum => match agg.arguments.first()?.logical_type()?.builtin()? {
                    Int2 | Int4 => Int8,
                    Int8 | Numeric => Numeric,
                    _ => return None,
                },
                _ => return None,
            },
            Self::Window(_) => Int8,
            Self::Coalesce { operands, .. } => return operands.first()?.logical_type(),
            Self::Case(case) => {
                let mut ty = case.otherwise.logical_type();
                for [_, value] in &case.arms {
                    ty = common(ty, value.logical_type());
                }
                return ty;
            }
            // Leave NULL untyped until a context or output boundary fixes its type.
            _ => return None,
        };
        Some(ty.type_ref())
    }
}

/// Determine an output type for already compatible branches. Comparisons
/// must retain both operand identities until operator selection.
pub fn common(left: Option<TypeRef>, right: Option<TypeRef>) -> Option<TypeRef> {
    use Builtin::*;
    let (Some(l), Some(r)) = (left, right) else {
        return left.or(right);
    };
    if l == r {
        return Some(l);
    }
    if l.oid == r.oid && l.collation == r.collation {
        return Some(TypeRef { typmod: -1, ..l });
    }
    let result = match (l.builtin()?, r.builtin()?) {
        (Int2 | Int4, Int2 | Int4) => Int4,
        (Int2 | Int4 | Int8, Int2 | Int4 | Int8) => Int8,
        (Int2 | Int4 | Int8 | Numeric, Int2 | Int4 | Int8 | Numeric) => Numeric,
        (Varchar | Text | Bpchar, Varchar | Text | Bpchar) => Text,
        _ => return None,
    };
    Some(result.type_ref())
}
