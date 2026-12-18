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

//! Derive exact storage keys. All residual predicates stay in the plan.
use crate::access::{equalities, IndexColumn, Rank};
use executor::plan::IndexSearch;
use query::{Expr, Predicate};
use values::ScalarValue;

/// Return a point or signed range including every matching row, or decline.
/// A covering request is subject to the same layout checks as a plain point.
/// Unsupported keys leave the index available to subsequent rules.
pub type IndexRule = fn(&[Predicate], &IndexColumn) -> Option<(Rank, IndexSearch)>;

pub fn equality(filter: &[Predicate], column: &IndexColumn) -> Option<(Rank, IndexSearch)> {
    if let Some(value) = equality_key(filter, column.id) {
        return Some((column.equality_rank(), IndexSearch::Point(value)));
    }
    None
}

pub fn range(filter: &[Predicate], column: &IndexColumn) -> Option<(Rank, IndexSearch)> {
    if !column.use_range {
        return None;
    }
    let (lower, upper) = crate::access::signed_range(filter, column.id)?;
    Some((Rank::IndexRange, IndexSearch::SignedRange { lower, upper }))
}

fn equality_key(filter: &[Predicate], column_id: u64) -> Option<ScalarValue> {
    equalities(filter, column_id).find_map(|(column, expression)| match expression {
        Expr::SignedInteger { value, .. } if column.column_type.sql_type.is_signed_integer() => {
            let value = ScalarValue::bigint(*value);
            value.validate_type(&column.column_type.sql_type).ok()?;
            Some(value)
        }
        Expr::Literal(literal)
            if column.column_type.sql_type.oid() == sql_types::Oid::NAME
                && matches!(literal.form, query::LiteralForm::Text) =>
        {
            ScalarValue::from_bytes(&column.column_type.sql_type, &literal.bytes).ok()
        }
        _ => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use charset::TextCollation;
    use query::{CatalogColumnId, ColumnIdentity, ComparisonType, Literal, LiteralForm, Var};
    use query::{ColumnRef, Comparison, RelationIndex};

    #[test]
    fn native_index_lookup_rejects_text_even_with_the_default_collation() {
        let lookup = |rule: TextCollation| {
            let column_type = sql_types::ColumnDesc::new(sql_types::SqlType::varchar(12, rule), false);
            let predicate = Predicate::Compare {
                operator: query::ComparisonOperator::Native(Comparison::Eq),
                comparison_type: ComparisonType::Text(rule),
                left: Expr::Column(ColumnRef::Column(Var {
                    relation: RelationIndex(0),
                    identity: ColumnIdentity::Catalog(CatalogColumnId(17)),
                    column_type: column_type.clone(),
                    width: catalog_types::ColumnWidth::Default,
                    generated: false,
                })),
                right: Expr::Literal(Box::new(Literal {
                    bytes: "É".as_bytes().into(),
                    return_type: column_type.sql_type,
                    form: LiteralForm::Text,
                })),
            };
            equality(
                &[predicate],
                &IndexColumn {
                    id: 17,
                    unique: false,
                    signed: false,
                    use_range: false,
                },
            )
        };
        assert!(lookup(TextCollation::C).is_none());
    }
}
