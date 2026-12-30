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
            || (target == Oid::ANY_RANGE && source == Some(Oid::INT4_RANGE))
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
