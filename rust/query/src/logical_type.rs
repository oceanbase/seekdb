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

use crate::{Expr, LiteralForm};
use ::types::expression::NumericFunction;
use ::types::{LogicalType, Oid};

impl Expr {
    pub fn logical_type(&self) -> Option<LogicalType> {
        match self {
            Self::Call { .. }
            | Self::Column(_)
            | Self::OuterColumn { .. }
            | Self::InsertedValue(_)
            | Self::Subquery { .. }
            | Self::OutputRef { .. }
            | Self::OuterOutput { .. }
            | Self::InsertSelectColumn { .. }
            | Self::Parameter(_)
            | Self::Boolean(_)
            | Self::Predicate(_)
            | Self::SignedInteger { .. }
            | Self::UnsignedInteger { .. }
            | Self::Collate { .. }
            | Self::Aggregate(_)
            | Self::Window(_) => self.try_return_type().cloned(),
            Self::DefaultColumn(expr) => expr.logical_type(),
            Self::Row(fields) => {
                let types = fields
                    .iter()
                    // PostgreSQL resolves a bare output string to text, but
                    // preserves an untyped literal inside an anonymous row.
                    .map(|field| match field {
                        Self::Null => Some(Oid::UNKNOWN.logical_type()),
                        Self::Literal(literal) if literal.form == LiteralForm::Text => {
                            Some(Oid::UNKNOWN.logical_type())
                        }
                        _ => field.logical_type(),
                    })
                    .collect::<Option<Vec<_>>>()?;
                Some(LogicalType::row(types))
            }
            Self::Literal(literal) => Some(match literal.form {
                LiteralForm::Text => LogicalType::TEXT,
                LiteralForm::Hex => LogicalType::BYTEA,
                LiteralForm::Decimal => LogicalType::NUMERIC,
                LiteralForm::Double => LogicalType::F64,
            }),
            Self::Arithmetic(expr) => common(expr.left.logical_type(), expr.right.logical_type()),
            Self::Negate(value) if matches!(**value, Self::UnsignedInteger { .. }) => {
                self.try_return_type().cloned()
            }
            Self::Negate(value) => value.logical_type(),
            Self::Numeric {
                function: NumericFunction::Abs,
                operands,
                ..
            }
            | Self::Coalesce { operands, .. } => operands.first()?.logical_type(),
            Self::Round { .. } => Some(LogicalType::NUMERIC),
            Self::StringLength { .. } => Some(LogicalType::I32),
            Self::StringEdit { .. } | Self::Concat { .. } => Some(LogicalType::TEXT),
            Self::Case(case) => {
                let mut result = case.otherwise.logical_type();
                for [_, value] in &case.arms {
                    result = common(result, value.logical_type());
                }
                result
            }
            // Leave NULL untyped until a context or output boundary fixes its type.
            _ => None,
        }
    }
}

/// Determine an output type for already compatible branches. Comparisons
/// must retain both operand identities until operator selection.
pub fn common(left: Option<LogicalType>, right: Option<LogicalType>) -> Option<LogicalType> {
    let (left, right) = match (left, right) {
        (Some(left), Some(right)) => (left, right),
        (value, None) | (None, value) => return value,
    };
    if left == right {
        return Some(left);
    }
    // The RECORD pseudotype OID alone never establishes compatibility.
    let pair = (left.builtin()?, right.builtin()?);
    if pair.0 == pair.1 && left.collation_oid() == right.collation_oid() {
        let unmodified = left.without_typmod();
        if unmodified == right.without_typmod() {
            return Some(unmodified);
        }
    }
    match pair {
        (Oid::INT2 | Oid::INT4, Oid::INT2 | Oid::INT4) => Some(LogicalType::I32),
        (Oid::INT2 | Oid::INT4 | Oid::INT8, Oid::INT2 | Oid::INT4 | Oid::INT8) => {
            Some(LogicalType::I64)
        }
        (
            Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::NUMERIC,
            Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::NUMERIC,
        ) => Some(LogicalType::NUMERIC),
        (Oid::VARCHAR | Oid::TEXT | Oid::BPCHAR, Oid::VARCHAR | Oid::TEXT | Oid::BPCHAR) => {
            Some(LogicalType::TEXT)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::types::LobSize;

    #[test]
    fn literal_projections_retain_their_sql_type_at_integer_boundaries() {
        let signed = |value| Expr::SignedInteger {
            value,
            length: 10,
            precision: 10,
        };
        let magnitude = Expr::UnsignedInteger {
            value: i64::MIN.unsigned_abs(),
            length: 19,
            precision: 19,
        };
        for (expression, expected) in [
            (Expr::Boolean(true), Oid::BOOL),
            (signed(i64::from(i32::MAX)), Oid::INT4),
            (signed(i64::from(i32::MAX) + 1), Oid::INT8),
            (magnitude.clone(), Oid::NUMERIC),
            (Expr::Negate(Box::new(magnitude)), Oid::INT8),
        ] {
            assert_eq!(expression.logical_type().unwrap().oid(), expected);
            assert_eq!(
                expression.projection_column().unwrap().logical_type.oid(),
                expected
            );
        }
    }

    #[test]
    fn stored_order_record_preserves_nested_declarations_and_member_order() {
        let state = LogicalType::named_enum(
            Oid(13070),
            [
                (Oid(13072), "queued".into()),
                (Oid(13075), "running".into()),
                (Oid(13074), "done".into()),
            ],
        )
        .unwrap();
        let item = LogicalType::row([
            LogicalType::numeric(9, 2).unwrap(),
            LogicalType::from_catalog(Oid::VARCHAR, 24, Oid::C_COLLATION).unwrap(),
            state,
        ]);
        let encoded = serde_json::to_vec(&item).unwrap();
        let restored: LogicalType = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(restored, item);
        assert_eq!(restored.physical_type(), None);
        assert!(restored.has_value_layout());
        let (index, label) = restored.bind_field("f2").unwrap();
        assert_eq!(
            (index, label.oid(), label.typmod(), label.collation_oid()),
            (1, Oid::VARCHAR, 24, Oid::C_COLLATION)
        );
        let members = restored.bind_field("f3").unwrap().1.enum_members().unwrap();
        assert_eq!(members.rank(members.oid("running").unwrap()), Some(1));
        let bad = String::from_utf8(encoded)
            .unwrap()
            .replace("running", "done");
        assert!(serde_json::from_str::<LogicalType>(&bad).is_err());
        assert!(common(Some(item), Some(LogicalType::row([]))).is_none());
    }

    #[test]
    fn stored_declarations_use_flat_oid_fields_and_validate_before_use() {
        for (declaration, json) in [
            (LogicalType::NULL, r#"{"oid":0,"typmod":-1,"collation":0}"#),
            (LogicalType::I64, r#"{"oid":20,"typmod":-1,"collation":0}"#),
            (
                LogicalType::numeric(9, 2).unwrap(),
                r#"{"oid":1700,"typmod":589830,"collation":0}"#,
            ),
            (
                Oid::VARCHAR.declared(20).unwrap(),
                r#"{"oid":1043,"typmod":24,"collation":100}"#,
            ),
            (
                LogicalType::row([]),
                r#"{"oid":2249,"typmod":-1,"collation":0,"fields":[]}"#,
            ),
            (
                LogicalType::varbinary(u32::MAX),
                r#"{"oid":17,"typmod":-1,"collation":0,"width":4294967295}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&declaration).unwrap(), json);
            assert_eq!(
                serde_json::from_str::<LogicalType>(json).unwrap(),
                declaration
            );
        }
        for bad in [
            r#"{"oid":0,"typmod":-1,"collation":100}"#,
            r#"{"oid":20,"typmod":24,"collation":0}"#,
            // A bounded VARCHAR has one canonical representation.
            r#"{"oid":1043,"typmod":-1,"collation":100,"width":20}"#,
            r#"{"oid":17,"typmod":-1,"collation":0,"width":8,"lob_size":"Tiny"}"#,
            r#"{"oid":13070,"typmod":-1,"collation":0,"members":[],"opaque":true}"#,
            r#"{"oid":20,"typmod":-1,"collation":0,"native":1}"#,
            r#"{"oid":1043,"typmod":24,"collation":65536}"#,
            r#"{"oid":65556,"typmod":-1,"collation":0}"#,
            r#"{"oid":20,"typmod":-1,"collation":0,"opaque":true}"#,
            r#"{"oid":2249,"typmod":-1,"collation":0}"#,
            r#"{"oid":20,"typmod":-1,"collation":0,"fields":[]}"#,
            r#"{"Builtin":{"oid":20,"typmod":-1,"collation":0}}"#,
            "12345678",
        ] {
            assert!(serde_json::from_str::<LogicalType>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn stored_text_tiers_share_the_text_oid_and_keep_their_size() {
        for (size, tag) in [
            (LobSize::Tiny, "Tiny"),
            (LobSize::Normal, "Normal"),
            (LobSize::Medium, "Medium"),
            (LobSize::Long, "Long"),
        ] {
            let json = format!(r#"{{"oid":25,"typmod":-1,"collation":950,"lob_size":"{tag}"}}"#);
            let declaration: LogicalType = serde_json::from_str(&json).unwrap();
            assert!(declaration.is_text_lob());
            assert_eq!(declaration.lob_size(), Some(size));
            assert_eq!(declaration.collation_oid(), Oid::C_COLLATION);
            assert_eq!(serde_json::to_string(&declaration).unwrap(), json);
        }
        for tier in ["TinyText", "I64", "Set"] {
            let bad = format!(r#"{{"oid":25,"typmod":-1,"collation":950,"lob_size":"{tier}"}}"#);
            assert!(serde_json::from_str::<LogicalType>(&bad).is_err());
        }
    }

    #[test]
    fn stored_bounds_and_extension_parameters_round_trip_without_narrowing() {
        let collation = LogicalType::TEXT.collation().unwrap();
        for declaration in [
            LogicalType::char(0, collation),
            LogicalType::varchar(u32::MAX, collation),
            LogicalType::text(LobSize::Medium, collation)
                .with_collation_oid(Oid::DEFAULT_COLLATION)
                .unwrap(),
            LogicalType::blob(LobSize::Long),
            LogicalType::opaque(Oid(u32::MAX), i32::MIN, Oid(u32::MAX)).unwrap(),
        ] {
            let encoded = serde_json::to_vec(&declaration).unwrap();
            let restored: LogicalType = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(restored, declaration);
        }
    }

    #[test]
    fn expression_result_keeps_only_shared_modifiers() {
        let first = LogicalType::numeric(9, 2).unwrap();
        let second = LogicalType::numeric(10, 2).unwrap();
        assert_eq!(
            common(Some(first.clone()), Some(first.clone())),
            Some(first.clone())
        );
        assert_eq!(
            common(Some(first), Some(second)),
            Some(LogicalType::NUMERIC)
        );
    }
}
