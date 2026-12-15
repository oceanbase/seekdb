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

use crate::{BoundParameter, Expr, LiteralForm};
use ::types::expression::NumericFunction;
use ::types::{Builtin, LogicalType};

impl Expr {
    pub fn logical_type(&self) -> Option<LogicalType> {
        use Builtin::*;
        let builtin = match self {
            Self::Call { return_type, .. } => return Some(return_type.clone()),
            Self::Column(column) | Self::OuterColumn { value: column, .. } => {
                return Some(column.descriptor().logical_type.clone())
            }
            Self::InsertedValue(column) => return Some(column.column_type.logical_type.clone()),
            Self::DefaultColumn(expr) => return expr.logical_type(),
            Self::Subquery { return_type, .. }
            | Self::OutputRef { return_type, .. }
            | Self::OuterOutput { return_type, .. }
            | Self::InsertSelectColumn { return_type, .. } => return return_type.clone(),
            Self::Parameter(BoundParameter::Prepare { logical_type, .. }) => {
                return logical_type.clone()
            }
            Self::Parameter(BoundParameter::Value { parameter_type, .. }) => {
                return Some(parameter_type.clone())
            }
            Self::Row(fields) => {
                let types = fields
                    .iter()
                    // PostgreSQL resolves a bare output string to text, but
                    // preserves an untyped literal inside an anonymous row.
                    .map(|field| match field {
                        Self::Null => Some(Unknown.logical_type()),
                        Self::Literal(literal) if literal.form == LiteralForm::Text => {
                            Some(Unknown.logical_type())
                        }
                        _ => field.logical_type(),
                    })
                    .collect::<Option<Vec<_>>>()?;
                return Some(LogicalType::row(types));
            }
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
            Self::Round { .. } => Numeric,
            Self::UnixTimestamp { return_type, .. } if return_type.is_decimal() => Numeric,
            Self::UnixTimestamp { .. } => Int8,
            Self::StringLength { .. } => Int4,
            Self::StringEdit { .. } | Self::Concat { .. } => Text,
            Self::Collate { .. } => return self.try_return_type().cloned(),
            Self::Aggregate(aggregate) => return aggregate.return_type.clone(),
            Self::Window(_) => Int8,
            Self::Coalesce { operands, .. } => return operands.first()?.logical_type(),
            Self::Case(case) => {
                let mut result = case.otherwise.logical_type();
                for [_, value] in &case.arms {
                    result = common(result, value.logical_type());
                }
                return result;
            }
            // Leave NULL untyped until a context or output boundary fixes its type.
            _ => return None,
        };
        Some(builtin.logical_type())
    }
}

/// Determine an output type for already compatible branches. Comparisons
/// must retain both operand identities until operator selection.
pub fn common(left: Option<LogicalType>, right: Option<LogicalType>) -> Option<LogicalType> {
    use Builtin::*;
    let (l, r) = match (left, right) {
        (Some(left), Some(right)) => (left, right),
        (value, None) | (None, value) => return value,
    };
    if l == r {
        return Some(l);
    }
    // The RECORD pseudotype OID alone never establishes compatibility.
    if l.builtin()? == r.builtin()? && l.collation_oid() == r.collation_oid() {
        let left = l.without_typmod();
        if left == r.without_typmod() {
            return Some(left);
        }
    }
    let result = match (l.builtin()?, r.builtin()?) {
        (Int2 | Int4, Int2 | Int4) => Int4,
        (Int2 | Int4 | Int8, Int2 | Int4 | Int8) => Int8,
        (Int2 | Int4 | Int8 | Numeric, Int2 | Int4 | Int8 | Numeric) => Numeric,
        (Varchar | Text | Bpchar, Varchar | Text | Bpchar) => Text,
        _ => return None,
    };
    Some(result.logical_type())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::types::Oid;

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
            LogicalType::from_catalog(Oid(1043), 24, Oid(950)).unwrap(),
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
            (1, Oid(1043), 24, Oid(950))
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
    fn stored_declarations_keep_q3_fields_and_validate_before_use() {
        for (declaration, json) in [
            (
                LogicalType::I64,
                r#"{"Builtin":{"oid":20,"typmod":-1,"collation":0}}"#,
            ),
            (
                LogicalType::numeric(9, 2).unwrap(),
                r#"{"Builtin":{"oid":1700,"typmod":589830,"collation":0}}"#,
            ),
            (
                Builtin::Varchar.declared(20).unwrap(),
                r#"{"Builtin":{"oid":1043,"typmod":24,"collation":100}}"#,
            ),
            (
                LogicalType::row([]),
                r#"{"Shared":{"Record":{"fields":[]}}}"#,
            ),
            (
                LogicalType::varbinary(u32::MAX),
                r#"{"Varbinary":{"max_bytes":4294967295}}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&declaration).unwrap(), json);
            assert_eq!(
                serde_json::from_str::<LogicalType>(json).unwrap(),
                declaration
            );
        }
        for bad in [
            r#"{"Builtin":{"oid":20,"typmod":24,"collation":0}}"#,
            r#"{"Builtin":{"oid":1043,"typmod":24,"collation":65536}}"#,
            r#"{"Builtin":{"oid":65556,"typmod":-1,"collation":0}}"#,
            r#"{"Shared":{"Opaque":{"oid":20,"typmod":-1,"collation":0}}}"#,
            r#"{"Bit":{"width":0}}"#,
            "12345678",
        ] {
            assert!(serde_json::from_str::<LogicalType>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn stored_text_tiers_keep_the_q3_spelling() {
        use ::types::LobSize;
        for (size, tag) in [
            (LobSize::Tiny, "TinyText"),
            (LobSize::Normal, "Text"),
            (LobSize::Medium, "MediumText"),
            (LobSize::Long, "LongText"),
        ] {
            let json = format!(r#"{{"Text":{{"tier":"{tag}","collation":950}}}}"#);
            let declaration: LogicalType = serde_json::from_str(&json).unwrap();
            assert!(declaration.is_text_lob());
            assert_eq!(declaration.lob_size(), Some(size));
            assert_eq!(declaration.collation_oid(), Oid::C_COLLATION);
            assert_eq!(serde_json::to_string(&declaration).unwrap(), json);
        }
        for tier in ["TinyBlob", "I64", "Set"] {
            let bad = format!(r#"{{"Text":{{"tier":"{tier}","collation":950}}}}"#);
            assert!(serde_json::from_str::<LogicalType>(&bad).is_err());
        }
    }

    #[test]
    fn stored_native_and_extension_parameters_round_trip_without_narrowing() {
        use std::sync::Arc;

        let collation = Builtin::Text.logical_type().collation().unwrap();
        let labels = || vec![Arc::from(&b"ok"[..])];
        for declaration in [
            LogicalType::char(0, collation),
            LogicalType::varchar(u32::MAX, collation),
            LogicalType::binary(u32::MAX),
            LogicalType::bit(64).unwrap(),
            LogicalType::datetime(6).unwrap(),
            LogicalType::timestamp(6).unwrap(),
            LogicalType::time(6).unwrap(),
            LogicalType::computed_floating(::types::LogicalType::F32, Some(0)).unwrap(),
            LogicalType::declare_floating(::types::LogicalType::UNSIGNED_F64, 255, Some(30))
                .unwrap(),
            LogicalType::text(::types::LobSize::Medium, collation)
                .with_collation_oid(Oid::DEFAULT_COLLATION)
                .unwrap(),
            LogicalType::blob(::types::LobSize::Long),
            LogicalType::enumeration(labels(), collation).unwrap(),
            LogicalType::set(labels(), collation).unwrap(),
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
            Some(Builtin::Numeric.logical_type())
        );
    }
}
