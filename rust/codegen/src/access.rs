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

//! Choose storage access for bound predicates and join keys.

mod fulltext;
pub(super) use fulltext::{fulltext_search, match_predicate};
use optimizer::Unsupported;
use catalog_types::FulltextIndex;
use executor::plan::{PrimaryKeySelection, PrimaryKeyOperand};
use values::ScalarValue;
use query::{
    BoundParameter, Var, Comparison, Expr, Predicate, RelationIndex,
    ColumnRef,
};
#[cfg(test)]
use charset::TextCollation;

pub(super) enum AccessStrategy<I> {
    Base(PrimaryKeySelection),
    Index { storage: I, value: ScalarValue },
    ParallelScan,
    Fulltext { index: FulltextIndex, matched: query::FulltextMatch, output: u64 },
}

/// Index hints after the session resolves their names against the table.
pub enum IndexPolicy {
    Automatic,
    AllowPrimary,
    ExcludePrimary,
    ForceIndex,
}

/// The catalog callback runs only if a secondary index can affect the choice.
/// A forced index without an eligible lookup produces no plan.
pub(super) fn read_access<I, E>(
    filter: &[Predicate],
    base_key: Option<u64>,
    policy: IndexPolicy,
    find_index: impl FnOnce(u64) -> Result<Option<(I, ScalarValue)>, E>,
) -> Result<Option<AccessStrategy<I>>, E> {
    let base = primary_access(filter, base_key);
    if !matches!(base, PrimaryKeySelection::Full) && matches!(policy, IndexPolicy::Automatic) {
        return Ok(Some(AccessStrategy::Base(base)));
    }
    if let Some(key) = base_key {
        if let Some((storage, value)) = find_index(key)? {
            return Ok(Some(AccessStrategy::Index { storage, value }));
        }
    }
    Ok(match policy {
        IndexPolicy::ForceIndex => None,
        IndexPolicy::ExcludePrimary => Some(AccessStrategy::Base(PrimaryKeySelection::Full)),
        IndexPolicy::Automatic | IndexPolicy::AllowPrimary => Some(AccessStrategy::Base(base)),
    })
}

fn equalities(filter: &[Predicate], id: u64) -> impl Iterator<Item = (&Var, &Expr)> {
    filter
        .iter()
        .filter_map(|predicate| match predicate {
            Predicate::Compare {
                operator: Comparison::Eq,
                left,
                right,
                ..
            } => Some([(left, right), (right, left)]),
            _ => None,
        })
        .flatten()
        .filter_map(move |(column, value)| match column {
            Expr::Column(ColumnRef::Column(column)) if column.catalog_id() == Some(query::CatalogColumnId(id)) => {
                Some((column, value))
            }
            _ => None,
        })
}

fn key_operand(expression: &Expr) -> Option<PrimaryKeyOperand> {
    match expression {
        Expr::SignedInteger { value, .. } => Some(PrimaryKeyOperand::Signed(*value)),
        Expr::Parameter(BoundParameter::Prepare { index, .. } | BoundParameter::Value { index, .. }) =>
            Some(PrimaryKeyOperand::Parameter(*index)),
        _ => None,
    }
}

pub(super) fn primary_access(filter: &[Predicate], key_id: Option<u64>) -> PrimaryKeySelection {
    let Some(id) = key_id else { return PrimaryKeySelection::Full };
    if let Some(key) = equalities(filter, id).find_map(|(_, value)| key_operand(value)) {
        return PrimaryKeySelection::Point(key);
    }
    primary_range(filter, id).unwrap_or(PrimaryKeySelection::Full)
}

fn primary_range(filter: &[Predicate], id: u64) -> Option<PrimaryKeySelection> {
    let primary = |expression: &Expr| {
        matches!(expression, Expr::Column(ColumnRef::Column(column)) if column.catalog_id() == Some(query::CatalogColumnId(id)))
    };
    for predicate in filter {
        if let Predicate::Between { subject, lower, upper, operators: [Comparison::Ge, Comparison::Le], negated: false, .. } = predicate {
            if primary(subject) {
                if let (Some(lower), Some(upper)) = (key_operand(lower), key_operand(upper)) {
                    return Some(PrimaryKeySelection::Range { lower, upper });
                }
            }
        }
    }
    let bound = |direction| filter.iter().find_map(|predicate| match predicate {
        Predicate::Compare { operator, left, right, .. } if *operator == direction && primary(left) =>
            key_operand(right),
        _ => None,
    });
    Some(PrimaryKeySelection::Range {
        lower: bound(Comparison::Ge)?,
        upper: bound(Comparison::Le)?,
    })
}

pub(super) fn index_search_key(filter: &[Predicate], column_id: u64) -> Option<ScalarValue> {
    equalities(filter, column_id).find_map(|(column, expression)| match expression {
        Expr::SignedInteger { value, .. }
            if column.column_type.logical_type.is_signed_integer() => {
            let value = ScalarValue::bigint(*value);
            value.validate_type(&column.column_type.logical_type).ok()?;
            Some(value)
        }
        Expr::Literal(literal)
            if column.column_type.logical_type.oid() == sql_types::Oid::NAME
                && matches!(literal.form, query::LiteralForm::Text) =>
        {
            ScalarValue::from_bytes(&column.column_type.logical_type, &literal.bytes).ok()
        }
        _ => None,
    })
}

pub(super) fn join_keys(conditions: &[Predicate], inner: RelationIndex) -> Result<Option<(Var, u64)>, Unsupported> {
    let [Predicate::Compare {
        operator,
        left: Expr::Column(ColumnRef::Column(left)),
        right: Expr::Column(ColumnRef::Column(right)),
        ..
    }] = conditions
    else {
        return Err(Unsupported);
    };
    let (outer_key, inner_key) = if left.relation != inner {
        (left, right)
    } else {
        (right, left)
    };
    if outer_key.relation.0 >= inner.0 || inner_key.relation != inner {
        return Err(Unsupported);
    }
    let inner_column = inner_key.catalog_id().ok_or(Unsupported)?;
    // The same payload layout can serve different SQL equality rules. Leave
    // the comparison as a filter unless an exact key probe is safe.
    match operator {
        Comparison::Eq if outer_key.column_type.logical_type == inner_key.column_type.logical_type =>
            Ok(Some((outer_key.clone(), inner_column.0))),
        Comparison::NullSafeEq => Err(Unsupported),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use query::{Literal, LiteralForm, CatalogColumnId, ColumnIdentity, ComparisonType};

    #[test]
    fn native_index_lookup_rejects_text_even_with_the_default_collation() {
        let lookup = |rule: TextCollation| {
            let column_type =
                sql_types::ColumnDesc::new(sql_types::SqlType::varchar(12, rule), false);
            let predicate = Predicate::Compare {
                operator: Comparison::Eq,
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
                    return_type: column_type.logical_type,
                    form: LiteralForm::Text,
                })),
            };
            index_search_key(&[predicate], 17)
        };
        assert!(lookup(TextCollation::C).is_none());
    }
}
