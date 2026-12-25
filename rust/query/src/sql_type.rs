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
use ::sql_types::{SqlType, Oid};

impl Expr {
    /// Predicates can compare binary-compatible inputs without materializing
    /// a cast. The stored definition must permit exactly those same inputs.
    pub fn comparison_relabel(&self, source: Option<Oid>, target: Oid) -> bool {
        match (source, target) {
            (Some(Oid::VARCHAR), Oid::TEXT) | (Some(Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGOPERATOR | Oid::REGOPER | Oid::REGCOLLATION | Oid::REGDATABASE | Oid::REGDICTIONARY | Oid::REGCLASS), Oid::OID) => true,
            // Empty input for "char" becomes a zero byte. NAME reserves
            // its last byte for a terminating zero.
            (None, Oid::CHAR) => matches!(self, Expr::Literal(literal)
                if literal.form == LiteralForm::Text && literal.bytes.len() == 1),
            (None, Oid::NAME) => matches!(self, Expr::Literal(literal)
                if literal.form == LiteralForm::Text
                    && literal.bytes.len() < target.len_bytes() as usize),
            // INT4 is binary compatible. INT8 requires the catalog's cast
            // function even when the literal fits in an OID.
            (Some(Oid::INT4), Oid::OID) =>
                matches!(self, Expr::SignedInteger { value, .. } if u32::try_from(*value).is_ok()),
            _ => false,
        }
    }

    pub(crate) fn accepts_comparison_type(&self, target: Oid) -> bool {
        if let Expr::Quantified { query, .. } = self {
            return query.accepts_comparison_type(target);
        }
        let source = self.sql_type().map(|ty| ty.base_type().oid());
        source == Some(target)
            || (target == Oid::ANYARRAY && source.is_some_and(|ty| ty.category() == "A"))
            || matches!(self, Expr::Null)
            || self.comparison_relabel(source, target)
            || (matches!(self, Expr::Literal(literal) if literal.form == LiteralForm::Text)
                && self.comparison_relabel(None, target))
    }

    /// Unconstrained literals in an ANY argument retain their unknown input
    /// identity, even though a string selected on its own defaults to text.
    pub fn argument_type(&self) -> SqlType {
        if matches!(self, Expr::Literal(literal) if literal.form == LiteralForm::Text
            && literal.return_type.oid().range_family().is_none()) {
            Oid::UNKNOWN.sql_type()
        } else {
            self.sql_type().unwrap_or_else(|| Oid::UNKNOWN.sql_type())
        }
    }

    pub fn sql_type(&self) -> Option<SqlType> {
        match self {
            Self::StatementTimestamp { .. }
            | Self::Call { .. }
            | Self::Column(_)
            | Self::OuterColumn { .. }
            | Self::DefaultColumn(_)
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
            | Self::Coalesce { .. }
            | Self::Case(_)
            | Self::Aggregate(_)
            | Self::Window(_) => self.try_return_type().cloned(),
            Self::Literal(literal) => Some(match literal.form {
                LiteralForm::Temporal | LiteralForm::EnumMember(_) | LiteralForm::EnumArray => literal.return_type.clone(),
                // Array and range constants keep their resolved type after folding.
                LiteralForm::Text if literal.return_type.oid().is_true_array()
                    || literal.return_type.oid().range_family().is_some() => literal.return_type.clone(),
                LiteralForm::Text => Oid::TEXT.sql_type(),
                LiteralForm::Hex => Oid::BYTEA.sql_type(),
                LiteralForm::Bit => Oid::BIT.sql_type(),
                LiteralForm::Decimal => Oid::NUMERIC.sql_type(),
                LiteralForm::Double => Oid::FLOAT8.sql_type(),
            }),
            Self::ConvertCharset { .. } => Some(Oid::TEXT.sql_type()),
            // Leave NULL untyped until a context or output boundary fixes its type.
            Self::Null | Self::UserVariable(_) | Self::Quantified { .. } | Self::Row(_)
            | Self::MatchAgainst { .. } | Self::ElasticMatch { .. } | Self::MatchScore => None,
        }
    }
}

/// Determine an output type for already compatible branches. Comparisons
/// must retain both operand identities until operator selection.
pub fn common(left: Option<SqlType>, right: Option<SqlType>) -> Option<SqlType> {
    let (left, right) = match (left, right) {
        (Some(left), Some(right)) => (left, right),
        (value, None) | (None, value) => return value,
    };
    if left == right {
        return Some(left);
    }
    let pair = (left.builtin()?, right.builtin()?);
    if pair.0 == pair.1 && left.collation_oid() == right.collation_oid() {
        let unmodified = left.without_typmod();
        if unmodified == right.without_typmod() {
            return Some(unmodified);
        }
    }
    match pair {
        (Oid::INT2 | Oid::INT4, Oid::INT2 | Oid::INT4) => Some(Oid::INT4.sql_type()),
        (Oid::INT2 | Oid::INT4 | Oid::INT8, Oid::INT2 | Oid::INT4 | Oid::INT8) => {
            Some(Oid::INT8.sql_type())
        }
        (
            Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::NUMERIC,
            Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::NUMERIC,
        ) => Some(Oid::NUMERIC.sql_type()),
        (Oid::VARCHAR | Oid::TEXT | Oid::BPCHAR, Oid::VARCHAR | Oid::TEXT | Oid::BPCHAR) => {
            Some(Oid::TEXT.sql_type())
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ::sql_types::LobSize;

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
            (magnitude, Oid::NUMERIC),
            (signed(i64::MIN), Oid::INT8),
        ] {
            assert_eq!(expression.sql_type().unwrap().oid(), expected);
            assert_eq!(
                expression.projection_column().unwrap().sql_type.oid(),
                expected
            );
        }
    }

    #[test]
    fn stored_enum_preserves_member_order() {
        let state = SqlType::named_enum(
            Oid(13070),
            [
                (Oid(13072), "queued".into()),
                (Oid(13075), "running".into()),
                (Oid(13074), "done".into()),
            ],
        )
        .unwrap();
        let encoded = serde_json::to_vec(&state).unwrap();
        let restored: SqlType = serde_json::from_slice(&encoded).unwrap();
        assert_eq!(restored, state);
        assert!(restored.supports_value());
        let members = restored.enum_members().unwrap();
        assert_eq!(members.rank(members.oid("running").unwrap()), Some(1));
        let bad = String::from_utf8(encoded)
            .unwrap()
            .replace("running", "done");
        assert!(serde_json::from_str::<SqlType>(&bad).is_err());
    }

    #[test]
    fn stored_declarations_use_flat_oid_fields_and_validate_before_use() {
        for (declaration, json) in [
            (SqlType::NULL, r#"{"oid":0,"typmod":-1,"collation":0}"#),
            (Oid::INT8.sql_type(), r#"{"oid":20,"typmod":-1,"collation":0}"#),
            (
                SqlType::numeric(9, 2).unwrap(),
                r#"{"oid":1700,"typmod":589830,"collation":0}"#,
            ),
            (
                Oid::VARCHAR.declared(20).unwrap(),
                r#"{"oid":1043,"typmod":24,"collation":100}"#,
            ),
            (
                SqlType::varbinary(u32::MAX),
                r#"{"oid":17,"typmod":-1,"collation":0,"width":4294967295}"#,
            ),
        ] {
            assert_eq!(serde_json::to_string(&declaration).unwrap(), json);
            assert_eq!(
                serde_json::from_str::<SqlType>(json).unwrap(),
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
            r#"{"oid":2249,"typmod":-1,"collation":0,"fields":[]}"#,
            r#"{"oid":20,"typmod":-1,"collation":0,"fields":[]}"#,
            r#"{"Builtin":{"oid":20,"typmod":-1,"collation":0}}"#,
            "12345678",
        ] {
            assert!(serde_json::from_str::<SqlType>(bad).is_err(), "{bad}");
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
            let declaration: SqlType = serde_json::from_str(&json).unwrap();
            assert!(declaration.is_text_lob());
            assert_eq!(declaration.lob_size(), Some(size));
            assert_eq!(declaration.collation_oid(), Oid::C_COLLATION);
            assert_eq!(serde_json::to_string(&declaration).unwrap(), json);
        }
        for tier in ["TinyText", "I64", "Set"] {
            let bad = format!(r#"{{"oid":25,"typmod":-1,"collation":950,"lob_size":"{tier}"}}"#);
            assert!(serde_json::from_str::<SqlType>(&bad).is_err());
        }
    }

    #[test]
    fn stored_bounds_and_extension_parameters_round_trip_without_narrowing() {
        let collation = Oid::TEXT.sql_type().collation().unwrap();
        for declaration in [
            SqlType::char(0, collation),
            SqlType::varchar(u32::MAX, collation),
            SqlType::text(LobSize::Medium, collation)
                .with_collation_oid(Oid::DEFAULT_COLLATION)
                .unwrap(),
            SqlType::blob(LobSize::Long),
            SqlType::opaque(Oid(u32::MAX), i32::MIN, Oid(u32::MAX)).unwrap(),
        ] {
            let encoded = serde_json::to_vec(&declaration).unwrap();
            let restored: SqlType = serde_json::from_slice(&encoded).unwrap();
            assert_eq!(restored, declaration);
        }
    }

    #[test]
    fn expression_result_keeps_only_shared_modifiers() {
        let first = SqlType::numeric(9, 2).unwrap();
        let second = SqlType::numeric(10, 2).unwrap();
        assert_eq!(
            common(Some(first.clone()), Some(first.clone())),
            Some(first.clone())
        );
        assert_eq!(
            common(Some(first), Some(second)),
            Some(Oid::NUMERIC.sql_type())
        );
    }
}
