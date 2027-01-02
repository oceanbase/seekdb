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

//! Comparison selected once for values of a common SQL type.

use crate::{record, FunctionContext, FunctionError as Error};
use charset::TextCollation;
use sql_types::{Oid, SqlType};
use std::cmp::Ordering;
use values::{ScalarValue, ScalarValueView};

/// Only these representations can bypass typed views without losing SQL
/// semantics. In particular, blank-padded strings need the declared type.
#[derive(Clone, Copy)]
pub enum ScalarOrder {
    Signed,
    Text(TextCollation),
    RecordArray,
    General,
}

impl ScalarOrder {
    /// Reject types that need catalog support before trying to coerce
    /// the other inputs. Untyped literals may still acquire an order.
    pub fn accepts_input(ty: &SqlType) -> bool {
        ty.builtin().is_some() || ty.is_named_enum()
    }

    /// A common scalar type must have a self-contained default order.
    /// Explicit operators and record descriptors are resolved separately.
    pub fn supports_common_type(ty: &SqlType) -> bool {
        ty.is_numeric()
            || ty.is_named_enum()
            || ty.text_collation().is_some()
            || matches!(
                ty.builtin(),
                Some(Oid::BOOL | Oid::DATE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ | Oid::BYTEA)
            )
    }

    pub fn bind(ty: &SqlType) -> Self {
        if ty.oid() == Oid::RECORD_ARRAY {
            return Self::RecordArray;
        }
        match ty.builtin() {
            Some(Oid::INT2 | Oid::INT4 | Oid::INT8) => Self::Signed,
            Some(Oid::TEXT | Oid::VARCHAR) => ty.text_collation().map_or(Self::General, Self::Text),
            _ => Self::General,
        }
    }

    /// NULL placement and specialized operator families belong to the caller.
    #[inline]
    pub fn simple_order(
        &self,
        left: &ScalarValue,
        right: &ScalarValue,
    ) -> Result<Option<Ordering>, Error> {
        Ok(match self {
            Self::Signed => left.as_i64()?.zip(right.as_i64()?).map(|(a, b)| a.cmp(&b)),
            Self::Text(rule) => left
                .as_bytes()?
                .zip(right.as_bytes()?)
                .map(|(a, b)| rule.compare(a, b)),
            Self::RecordArray => match (left.record_array_types(), right.record_array_types()) {
                (Some(a), Some(b)) => Some(record::array_order((left, a), (right, b))?),
                _ => None,
            },
            Self::General => None,
        })
    }
}

fn compare_choice(
    left: ScalarValueView<'_>,
    right: ScalarValueView<'_>,
    collation: Option<TextCollation>,
) -> Result<Ordering, Error> {
    if let Some(order) = crate::builtins::compare_promoted(left, right)? {
        return Ok(order);
    }
    Ok(match collation {
        Some(rule) => left.compare_text(right, rule)?,
        None => left.compare(right)?,
    })
}

impl ScalarOrder {
    /// Extrema require a complete key. Unlike sorting a stored value, there
    /// is no fallback to a representation without anonymous field types.
    #[inline]
    pub fn compare_non_null(
        &self,
        ty: &SqlType,
        left: &ScalarValue,
        right: &ScalarValue,
    ) -> Result<Ordering, Error> {
        match self.simple_order(left, right) {
            Ok(Some(order)) => Ok(order),
            Err(Error::TypeMismatch) if matches!(self, Self::RecordArray) => {
                Err(Error::Function(Box::new(sql_error::Diagnostic::error(
                    sql_error::SqlState::DATATYPE_MISMATCH,
                    "cannot compare record arrays with incompatible element types",
                ))))
            }
            Err(e) => Err(e),
            Ok(None) if matches!(self, Self::RecordArray) => {
                Err(Error::Function(Box::new(sql_error::Diagnostic::error(
                    sql_error::SqlState::FEATURE_NOT_SUPPORTED,
                    "record array comparison requires element descriptors",
                ))))
            }
            Ok(None) => crate::compare_for_ordering(
                left.view(ty)?,
                right.view(ty)?,
                values::NullOrder::Last,
            ),
        }
    }
}

/// A native SQL comparison may promote distinct numeric types or have
/// an explicit collation. User operators never pass through this path.
pub struct NativeComparison {
    collation: Option<TextCollation>,
    left_type: SqlType,
    right_type: SqlType,
    order: ScalarOrder,
}

impl NativeComparison {
    pub fn bind(left: &SqlType, right: &SqlType, collation: Option<TextCollation>) -> Self {
        let order =
            if left == right && collation.is_none_or(|rule| Some(rule) == left.text_collation()) {
                ScalarOrder::bind(left)
            } else {
                ScalarOrder::General
            };

        Self {
            collation,
            left_type: left.clone(),
            right_type: right.clone(),
            order,
        }
    }
    pub fn compare(
        &self,
        left: &ScalarValue,
        right: &ScalarValue,
        context: &FunctionContext<'_>,
    ) -> Result<Ordering, Error> {
        let Self {
            collation,
            left_type,
            right_type,
            order,
        } = self;
        let ordering = if let Some(order) = order.simple_order(left, right)? {
            order
        } else if let Some(fields) = left_type.record_fields() {
            record::anonymous_order(
                left.as_bytes()?.ok_or(Error::TypeMismatch)?,
                right.as_bytes()?.ok_or(Error::TypeMismatch)?,
                fields,
                left.nested_records(),
                right.nested_records(),
            )?
        } else if left_type.is_composite() && right_type.is_composite() {
            let types = context.services.composite_types(left_type.oid())?;
            if left_type.oid() != right_type.oid() {
                let other = context.services.composite_types(right_type.oid())?;
                if let Some(report) = crate::record_mismatch(types.iter(), other.iter(), &|oid| {
                    Ok::<_, Error>(oid.display_name().to_string())
                })? {
                    return Err(Error::Function(Box::new(report)));
                }
            }
            record::field_order(
                left.as_bytes()?.ok_or(Error::TypeMismatch)?,
                right.as_bytes()?.ok_or(Error::TypeMismatch)?,
                types.iter(),
            )?
        } else {
            compare_choice(left.view(left_type)?, right.view(right_type)?, *collation)?
        };

        Ok(ordering)
    }
}

/// Row predicates check record versions only for fields reached by the comparison.
pub fn compare_row_field(
    left: &ScalarValue,
    right: &ScalarValue,
    a: ScalarValueView<'_>,
    b: ScalarValueView<'_>,
) -> Result<Ordering, Error> {
    let lhs = left.nested_records();
    let rhs = right.nested_records();
    let order = match (a, b) {
        (
            values::ScalarValueView::Text {
                bytes: x,
                declaration,
                ..
            },
            values::ScalarValueView::Text { bytes: y, .. },
        ) if (!lhs.is_empty() || !rhs.is_empty()) && declaration.record_fields().is_some() => {
            let fields = declaration.record_fields().ok_or(Error::InvalidProgram)?;
            record::anonymous_order(x, y, fields, lhs, rhs)?
        }
        _ => {
            left.check_record_output()?;
            right.check_record_output()?;
            compare_choice(a, b, None)?
        }
    };
    Ok(order)
}
