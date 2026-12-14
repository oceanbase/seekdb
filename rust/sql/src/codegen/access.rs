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
use crate::logical_plan::Unsupported;
use catalog_metadata::{column_history::ColumnKind, FulltextIndex};
use executor::plan::{PrimaryKeySelection, PrimaryKeyOperand};
use values::ScalarValue;
use binding::bound::{
    BoundParameter, ColumnRef, Comparison, BoundExpr, LiteralForm, BoundPredicate, RelationId,
    BoundColumnRef,
};
use types::LogicalTypeId;
use charset::compat::BINARY_COLLATION;
use charset::TextCollation;

pub(super) enum AccessStrategy<I> {
    Base(PrimaryKeySelection),
    Index { storage: I, value: ScalarValue },
    ParallelScan,
    Fulltext { index: FulltextIndex, matched: binding::bound::FulltextMatch, output: u64 },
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
    filter: &[BoundPredicate],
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

fn equalities(filter: &[BoundPredicate], id: u64) -> impl Iterator<Item = (&ColumnRef, &BoundExpr)> {
    filter
        .iter()
        .filter_map(|predicate| match predicate {
            BoundPredicate::Compare {
                operator: Comparison::Equal,
                left,
                right,
                ..
            } => Some([(left, right), (right, left)]),
            _ => None,
        })
        .flatten()
        .filter_map(move |(column, value)| match column {
            BoundExpr::Column(BoundColumnRef::Column(column)) if column.catalog_id() == Some(binding::bound::CatalogColumnId(id)) => {
                Some((column, value))
            }
            _ => None,
        })
}

fn key_operand(expression: &BoundExpr) -> Option<PrimaryKeyOperand> {
    match expression {
        BoundExpr::SignedInteger { value, .. } => Some(PrimaryKeyOperand::Signed(*value)),
        BoundExpr::Parameter(BoundParameter::Prepare { index, .. } | BoundParameter::Value { index, .. }) =>
            Some(PrimaryKeyOperand::Parameter(*index)),
        _ => None,
    }
}

pub(super) fn primary_access(filter: &[BoundPredicate], key_id: Option<u64>) -> PrimaryKeySelection {
    let Some(id) = key_id else { return PrimaryKeySelection::Full };
    if let Some(key) = equalities(filter, id).find_map(|(_, value)| key_operand(value)) {
        return PrimaryKeySelection::Point(key);
    }
    primary_range(filter, id).unwrap_or(PrimaryKeySelection::Full)
}

fn primary_range(filter: &[BoundPredicate], id: u64) -> Option<PrimaryKeySelection> {
    let primary = |expression: &BoundExpr| {
        matches!(expression, BoundExpr::Column(BoundColumnRef::Column(column)) if column.catalog_id() == Some(binding::bound::CatalogColumnId(id)))
    };
    for predicate in filter {
        if let BoundPredicate::Between { subject, lower, upper, negated: false, .. } = predicate {
            if primary(subject) {
                if let (Some(lower), Some(upper)) = (key_operand(lower), key_operand(upper)) {
                    return Some(PrimaryKeySelection::Range { lower, upper });
                }
            }
        }
    }
    let bound = |direction| filter.iter().find_map(|predicate| match predicate {
        BoundPredicate::Compare { operator, left, right, .. } if *operator == direction && primary(left) =>
            key_operand(right),
        _ => None,
    });
    Some(PrimaryKeySelection::Range {
        lower: bound(Comparison::GreaterEqual)?,
        upper: bound(Comparison::LessEqual)?,
    })
}

pub(super) fn index_search_key(filter: &[BoundPredicate], column_id: u64) -> Option<ScalarValue> {
    equalities(filter, column_id).find_map(|(column, expression)| match expression {
        BoundExpr::SignedInteger { value, .. } => Some(ScalarValue::bigint(*value)),
        BoundExpr::Literal(literal)
            if column.column_type.id() == LogicalTypeId::Varchar
                && column.column_type.collation()
                    == literal
                        .return_type
                        .collation()
                        .map_or(BINARY_COLLATION, TextCollation::catalog_id) =>
        {
            match (
                literal
                    .return_type
                    .collation()
                    .map_or(BINARY_COLLATION, TextCollation::catalog_id),
                literal.form,
            ) {
                (BINARY_COLLATION, LiteralForm::Hex | LiteralForm::Text) => {
                    Some(ScalarValue::binary(literal.bytes.as_ref().into()))
                }
                (id, LiteralForm::Text) => {
                    let rule = TextCollation::from_catalog_id(id)?;
                    ColumnKind::Utf8mb4(rule)
                        .supports_native_index_key()
                        .then(|| ScalarValue::text(literal.bytes.as_ref().into(), rule))
                }
                _ => None,
            }
        }
        _ => None,
    })
}

pub(super) fn join_keys(conditions: &[BoundPredicate]) -> Result<(ColumnRef, u64), Unsupported> {
    let [BoundPredicate::Compare {
        operator: Comparison::Equal,
        left: BoundExpr::Column(BoundColumnRef::Column(left)),
        right: BoundExpr::Column(BoundColumnRef::Column(right)),
        ..
    }] = conditions
    else {
        return Err(Unsupported.into());
    };
    let (outer_key, inner_key) = if left.relation == RelationId(0) {
        (left, right)
    } else {
        (right, left)
    };
    if outer_key.relation != RelationId(0)
        || inner_key.relation != RelationId(1)
        || outer_key.column_type.id() != inner_key.column_type.id()
        || outer_key.column_type.collation() != inner_key.column_type.collation()
    {
        return Err(Unsupported.into());
    }
    let inner_column = inner_key.catalog_id().ok_or(Unsupported)?;
    Ok((outer_key.clone(), inner_column.0))
}

#[cfg(test)]
mod tests {
    use super::*;
    use binding::bound::{BoundLiteral, CatalogColumnId, ColumnIdentity, ComparisonType};

    #[test]
    fn text_index_lookup_preserves_the_supported_collation() {
        let lookup = |rule: TextCollation| {
            let column_type =
                types::ColumnDesc::new(types::LogicalType::varchar(12, rule), false);
            let predicate = BoundPredicate::Compare {
                operator: Comparison::Equal,
                comparison_type: ComparisonType::Text(rule),
                left: BoundExpr::Column(BoundColumnRef::Column(ColumnRef {
                    relation: RelationId(0),
                    identity: ColumnIdentity::Catalog(CatalogColumnId(17)),
                    column_type: column_type.clone(),
                    width: catalog_metadata::ColumnWidth::Default,
                    generated: false,
                })),
                right: BoundExpr::Literal(Box::new(BoundLiteral {
                    bytes: "É".as_bytes().into(),
                    return_type: column_type.logical_type,
                    form: LiteralForm::Text,
                })),
            };
            index_search_key(&[predicate], 17)
        };
        assert!(
            matches!(lookup(TextCollation::Utf8mb4GeneralCi).as_ref().map(ScalarValue::view), Some(values::ScalarValueView::Text { bytes, collation: text_type, .. })
            if bytes == "É".as_bytes() && text_type == TextCollation::Utf8mb4GeneralCi)
        );
        assert!(lookup(TextCollation::Utf8mb4UnicodeCi).is_none());
        assert!(lookup(TextCollation::Utf8mb4Bin).is_none());
    }
}
