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

//! Rewrite bound predicates and select access paths using logical column identities.

mod rewrite;

mod ann;
mod fulltext;
use fulltext::optimize_fulltext;
use ann::optimize_ann;

use catalog_metadata::{AnnIndex, FulltextIndex};
use physical_plan::{PrimaryKeySelection, PrimaryKeyOperand};
use row_data::Value;
use bound_statement::{
    BoundParameter, ColumnRef, Comparison, BoundExpr, LiteralForm, BoundQuery, BoundPredicate, RelationId, Source,
    SourceId, BoundColumnRef,
};
use sql_types::column::{ScalarType, BINARY_COLLATION, UTF8MB4_GENERAL_CI};
use sql_types::{CollationCoercibility, TextCollation, TextType};

#[derive(Debug)]
pub struct Unsupported;

pub(super) struct OptimizedQuery<'sql, I> {
    pub query: BoundQuery<'sql>,
    pub strategy: ReadStrategy<I>,
}

pub(super) enum ReadStrategy<I> {
    Table {
        relation: RelationId,
        access: AccessStrategy<I>,
    },
    IndexNestedLoop {
        outer_key: ColumnRef,
        inner: RelationId,
        index: I,
        conditions: SourceId,
    },
}

pub(super) enum AccessStrategy<I> {
    Base(PrimaryKeySelection),
    Index { storage: I, value: Value },
    ParallelScan,
    Ann { index: AnnIndex, order: bound_statement::AnnOrder, output: u64 },
    Fulltext { index: FulltextIndex, matched: bound_statement::FulltextMatch, output: u64 },
}

/// Catalog and storage facts for selecting one access path on an authorized table.
pub trait TableIndexes {
    type Table;
    type Storage;
    type Error: From<Unsupported>;

    fn ann(&mut self) -> Result<Vec<AnnIndex>, Self::Error>;
    fn fulltext(&mut self, table: &Self::Table) -> Result<Vec<FulltextIndex>, Self::Error>;
    fn ordinary(&mut self, table: &Self::Table) -> Result<(), Self::Error>;
    fn secondary(
        &mut self, table: &Self::Table, primary: u64, match_column: impl FnMut(u64) -> Option<Value>,
    ) -> Result<Option<(Self::Storage, Value)>, Self::Error>;
}

pub(super) fn check_native_query(query: &BoundQuery<'_>) -> Result<(), Unsupported> {
    if query.options.calc_found_rows || query.options.straight_join
        || query.lock.is_some() || query.output_target.is_some()
        || query.grouping.as_ref().is_some_and(|grouping| grouping.rollup || query.approximate.is_some())
        || !query.having.is_empty()
        || !query.named_window_columns.is_empty() || !query.subqueries.is_empty()
        || !query.common_tables.is_empty() || query.set.is_some()
    {
        return Err(Unsupported);
    }
    Ok(())
}

pub(super) fn shared_projection_slot(
    expression: &bound_statement::BoundExpr, program: &scalar::PhysicalExpr,
    previous: &[&bound_statement::BoundExpr],
) -> Option<usize> {
    if program.input_slot().is_some() || !program.is_row_deterministic() {
        return None;
    }
    previous.iter().position(|prior| *prior == expression)
}

pub(super) fn optimize_native_table<'sql, C: TableIndexes>(
    query: BoundQuery<'sql>, table: &C::Table, base_key: Option<u64>, policy: IndexPolicy, parallel: bool,
    indexes: &mut C,
) -> Result<OptimizedQuery<'sql, C::Storage>, C::Error> {
    check_native_query(&query)?;
    let fulltext = fulltext::match_predicate(&query.filter).is_some();
    if (query.ann.is_some() || fulltext)
        && (query.options.distinct || parallel || !matches!(policy, IndexPolicy::Automatic)) {
        return Err(Unsupported.into());
    }
    if query.ann.is_some() {
        if fulltext {
            return Err(Unsupported.into());
        }
        Ok(optimize_ann(query, indexes.ann()?)?)
    } else if fulltext::match_predicate(&query.filter).is_some() {
        Ok(optimize_fulltext(query, indexes.fulltext(table)?)?)
    } else {
        indexes.ordinary(table)?;
        optimize_table(query, base_key, policy, parallel, |filter, primary| {
            indexes.secondary(table, primary, |column| index_search_key(filter, column))
        })
    }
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
fn read_access<I, E>(
    filter: &[BoundPredicate],
    base_key: Option<u64>,
    policy: IndexPolicy,
    find_index: impl FnOnce(u64) -> Result<Option<(I, Value)>, E>,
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
            BoundExpr::Column(BoundColumnRef::Column(column)) if column.catalog_id() == Some(bound_statement::CatalogColumnId(id)) => {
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
        matches!(expression, BoundExpr::Column(BoundColumnRef::Column(column)) if column.catalog_id() == Some(bound_statement::CatalogColumnId(id)))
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

fn index_search_key(filter: &[BoundPredicate], column_id: u64) -> Option<Value> {
    equalities(filter, column_id).find_map(|(column, expression)| match expression {
        BoundExpr::SignedInteger { value, .. } => Some(Value::Signed(*value)),
        BoundExpr::Literal(literal)
            if column.ty.scalar == ScalarType::Varchar
                && column.ty.collation == literal.ty.collation =>
        {
            match (literal.ty.collation, literal.form) {
                (BINARY_COLLATION, LiteralForm::Hex | LiteralForm::Text) => {
                    Some(Value::Binary(literal.bytes.as_ref().into()))
                }
                (UTF8MB4_GENERAL_CI, LiteralForm::Text) => Some(Value::Text(
                    literal.bytes.as_ref().into(),
                    TextType::utf8mb4(
                        TextCollation::Utf8mb4GeneralCi,
                        CollationCoercibility::Coercible,
                    ),
                )),
                _ => None,
            }
        }
        _ => None,
    })
}

fn optimize_table<I, E: From<Unsupported>>(
    mut query: BoundQuery<'_>,
    primary_key: Option<u64>,
    policy: IndexPolicy,
    parallel: bool,
    find_index: impl FnOnce(&[BoundPredicate], u64) -> Result<Option<(I, Value)>, E>,
) -> Result<OptimizedQuery<'_, I>, E> {
    check_native_query(&query)?;
    if query.ann.is_some() || fulltext::match_predicate(&query.filter).is_some() {
        return Err(Unsupported.into());
    }
    let Some(Source::Table(relation @ RelationId(0))) = query.sources.single_root() else {
        return Err(Unsupported.into());
    };
    let relation = *relation;
    rewrite::query(&mut query);
    let access = match read_access(&query.filter, primary_key, policy, |key| {
        find_index(&query.filter, key)
    })? {
        Some(AccessStrategy::Base(PrimaryKeySelection::Full)) if parallel => AccessStrategy::ParallelScan,
        Some(access) => access,
        None => return Err(Unsupported.into()),
    };
    Ok(OptimizedQuery {
        query,
        strategy: ReadStrategy::Table { relation, access },
    })
}

pub(super) fn optimize_join<I, E: From<Unsupported>>(
    mut query: BoundQuery<'_>,
    primary_key: u64,
    find_index: impl FnOnce(u64, u64) -> Result<Option<I>, E>,
) -> Result<OptimizedQuery<'_, I>, E> {
    check_native_query(&query)?;
    if query.ann.is_some() || fulltext::match_predicate(&query.filter).is_some() {
        return Err(Unsupported.into());
    }
    rewrite::query(&mut query);
    let root = query.sources.root_id().ok_or(Unsupported)?;
    let Some(Source::Join {
        kind,
        left,
        right,
        conditions,
        keys,
    }) = query.sources.get(root)
    else {
        return Err(Unsupported.into());
    };
    if !matches!(
        *kind,
        bound_statement::JoinKind::Inner | bound_statement::JoinKind::Straight
    ) || !matches!(query.sources.get(*left), Some(Source::Table(RelationId(0))))
        || !matches!(
            query.sources.get(*right),
            Some(Source::Table(RelationId(1)))
        )
        || !keys.is_empty()
    {
        return Err(Unsupported.into());
    }
    let [BoundPredicate::Compare {
        operator: Comparison::Equal,
        left: BoundExpr::Column(BoundColumnRef::Column(left)),
        right: BoundExpr::Column(BoundColumnRef::Column(right)),
        ..
    }] = conditions.as_slice()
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
        || outer_key.ty.scalar != inner_key.ty.scalar
        || outer_key.ty.collation != inner_key.ty.collation
    {
        return Err(Unsupported.into());
    }
    let inner_column = inner_key.catalog_id().ok_or(Unsupported)?;
    let index = find_index(primary_key, inner_column.0)?.ok_or(Unsupported)?;
    let strategy = ReadStrategy::IndexNestedLoop {
        outer_key: *outer_key,
        inner: inner_key.relation,
        index,
        conditions: root,
    };
    Ok(OptimizedQuery { query, strategy })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bound_statement::{SourceId, Sources};
    use sql_types::{IntegerType, IntegerWidth};

    #[test]
    fn singleton_membership_becomes_a_primary_key_lookup() {
        let relation = RelationId(0);
        let root = SourceId(0);
        let column = ColumnRef {
            relation,
            identity: bound_statement::ColumnIdentity::Catalog(bound_statement::CatalogColumnId(17)),
            generated: false,
            ty: sql_types::column::ColumnType {
                scalar: ScalarType::Integer(IntegerType::Signed(IntegerWidth::Bits32)),
                nullable: false,
                precision: 11,
                scale: 0,
                length: 11,
                length_in_characters: false,
                collation: BINARY_COLLATION,
            },
        };
        let query = BoundQuery {
            options: Default::default(),
            hints: Default::default(),
            lock: None,
            output_target: None,
            relations: Vec::new(),
            named_window_columns: Vec::new(),
            grouping: None,
            having: Vec::new(),
            warnings: Vec::new(),
            order: Vec::new(),
            approximate: None,
            ann: None,
            subqueries: Vec::new(),
            common_tables: Vec::new(),
            set: None,
            sources: Sources {
                nodes: vec![(root, Source::Table(relation))],
                roots: vec![root],
            },
            filter: vec![BoundPredicate::Membership {
                comparison_type: bound_statement::ComparisonType::Value,
                subject: BoundExpr::Column(BoundColumnRef::Column(column)),
                values: vec![BoundExpr::SignedInteger {
                    value: 7,
                    length: 1,
                    precision: 1,
                }],
                negated: false,
            }],
            projection: vec![],
            limit: None,
        };
        let plan = optimize_table::<(), Unsupported>(
            query,
            Some(column.catalog_id().unwrap().0),
            IndexPolicy::Automatic,
            false,
            |_, _| panic!("the primary-key lookup needs no secondary index"),
        )
        .unwrap();
        assert!(matches!(
            plan.strategy,
            ReadStrategy::Table {
                access: AccessStrategy::Base(PrimaryKeySelection::Point(PrimaryKeyOperand::Signed(7))),
                ..
            }
        ));
    }
}
