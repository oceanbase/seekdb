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
pub use fulltext::{FulltextIndex, optimize_fulltext};
pub use ann::{optimize_ann, AnnIndex};

use row_data::Value;
use sql_logical_plan::{
    ColumnRef, Comparison, Expression, LiteralForm, LogicalQuery, Predicate, RelationId, Source,
    SourceId, ValueRef,
};
use sql_types::column::{ScalarType, BINARY_COLLATION, UTF8MB4_GENERAL_CI};
use sql_types::{CollationCoercibility, TextCollation, TextType};

#[derive(Debug)]
pub struct Unsupported;

pub struct OptimizedQuery<'sql, I> {
    pub query: LogicalQuery<'sql>,
    pub strategy: ReadStrategy<I>,
}

pub enum ReadStrategy<I> {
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

pub enum AccessStrategy<I> {
    Full,
    PrimaryKey(i64),
    Index { storage: I, value: Value },
    ParallelScan,
    Ann { index: AnnIndex, order: sql_logical_plan::AnnOrder, output: u64 },
    Fulltext { index: FulltextIndex, matched: sql_logical_plan::FulltextMatch, output: u64 },
}

/// Catalog and storage facts for selecting one access path on an authorized table.
pub trait TableIndexes {
    type Storage;
    type Error: From<Unsupported>;

    fn ann(&mut self) -> Result<Vec<AnnIndex>, Self::Error>;
    fn fulltext(&mut self) -> Result<Vec<FulltextIndex>, Self::Error>;
    fn ordinary(&mut self) -> Result<(), Self::Error>;
    fn secondary(&mut self, filter: &[Predicate], primary: u64)
        -> Result<Option<(Self::Storage, Value)>, Self::Error>;
}

pub fn optimize_native_table<'sql, C: TableIndexes>(
    query: LogicalQuery<'sql>, base_key: Option<u64>, policy: IndexPolicy, parallel: bool,
    indexes: &mut C,
) -> Result<OptimizedQuery<'sql, C::Storage>, C::Error> {
    if query.ann.is_some() {
        Ok(optimize_ann(query, indexes.ann()?)?)
    } else if query.fulltext.is_some() {
        Ok(optimize_fulltext(query, indexes.fulltext()?)?)
    } else {
        indexes.ordinary()?;
        optimize_table(query, base_key, policy, parallel, |filter, primary| {
            indexes.secondary(filter, primary)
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
    filter: &[Predicate],
    base_key: Option<u64>,
    policy: IndexPolicy,
    find_index: impl FnOnce(u64) -> Result<Option<(I, Value)>, E>,
) -> Result<Option<AccessStrategy<I>>, E> {
    let base = primary_key_lookup(filter, base_key)
        .map_or(AccessStrategy::Full, AccessStrategy::PrimaryKey);
    if matches!(base, AccessStrategy::PrimaryKey(_)) && matches!(policy, IndexPolicy::Automatic) {
        return Ok(Some(base));
    }
    if let Some(key) = base_key {
        if let Some((storage, value)) = find_index(key)? {
            return Ok(Some(AccessStrategy::Index { storage, value }));
        }
    }
    Ok(match policy {
        IndexPolicy::ForceIndex => None,
        IndexPolicy::ExcludePrimary => Some(AccessStrategy::Full),
        IndexPolicy::Automatic | IndexPolicy::AllowPrimary => Some(base),
    })
}

fn equalities(filter: &[Predicate], id: u64) -> impl Iterator<Item = (&ColumnRef, &Expression)> {
    filter
        .iter()
        .filter_map(|predicate| match predicate {
            Predicate::Compare {
                operator: Comparison::Equal,
                left,
                right,
            } => Some([(left, right), (right, left)]),
            _ => None,
        })
        .flatten()
        .filter_map(move |(column, value)| match column {
            Expression::Column(ValueRef::Column(column)) if column.id == id => {
                Some((column, value))
            }
            _ => None,
        })
}

pub fn primary_key_lookup(filter: &[Predicate], key_id: Option<u64>) -> Option<i64> {
    key_id.and_then(|id| {
        equalities(filter, id).find_map(|(_, expression)| match expression {
            Expression::SignedInteger { value, .. } => Some(*value),
            _ => None,
        })
    })
}

pub fn index_search_key(filter: &[Predicate], column_id: u64) -> Option<Value> {
    equalities(filter, column_id).find_map(|(column, expression)| match expression {
        Expression::SignedInteger { value, .. } => Some(Value::Signed(*value)),
        Expression::Literal(literal)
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

pub fn optimize_table<I, E: From<Unsupported>>(
    mut query: LogicalQuery<'_>,
    primary_key: Option<u64>,
    policy: IndexPolicy,
    parallel: bool,
    find_index: impl FnOnce(&[Predicate], u64) -> Result<Option<(I, Value)>, E>,
) -> Result<OptimizedQuery<'_, I>, E> {
    if query.ann.is_some() || query.fulltext.is_some() {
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
        Some(AccessStrategy::Full) if parallel => AccessStrategy::ParallelScan,
        Some(access) => access,
        None => return Err(Unsupported.into()),
    };
    Ok(OptimizedQuery {
        query,
        strategy: ReadStrategy::Table { relation, access },
    })
}

pub fn optimize_join<I, E: From<Unsupported>>(
    mut query: LogicalQuery<'_>,
    primary_key: u64,
    find_index: impl FnOnce(u64, u64) -> Result<Option<I>, E>,
) -> Result<OptimizedQuery<'_, I>, E> {
    if query.ann.is_some() || query.fulltext.is_some() {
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
        sql_logical_plan::JoinKind::Inner | sql_logical_plan::JoinKind::Straight
    ) || !matches!(query.sources.get(*left), Some(Source::Table(RelationId(0))))
        || !matches!(
            query.sources.get(*right),
            Some(Source::Table(RelationId(1)))
        )
        || !keys.is_empty()
    {
        return Err(Unsupported.into());
    }
    let [Predicate::Compare {
        operator: Comparison::Equal,
        left: Expression::Column(ValueRef::Column(left)),
        right: Expression::Column(ValueRef::Column(right)),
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
    let index = find_index(primary_key, inner_key.id)?.ok_or(Unsupported)?;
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
    use sql_logical_plan::{SourceId, Sources};
    use sql_types::{IntegerType, IntegerWidth};

    #[test]
    fn singleton_membership_becomes_a_primary_key_lookup() {
        let relation = RelationId(0);
        let root = SourceId(0);
        let column = ColumnRef {
            relation,
            id: 17,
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
        let query = LogicalQuery {
            ann: None,
            fulltext: None,
            sources: Sources {
                nodes: vec![(root, Source::Table(relation))],
                roots: vec![root],
            },
            filter: vec![Predicate::Membership {
                subject: Expression::Column(ValueRef::Column(column)),
                values: vec![Expression::SignedInteger {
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
            Some(column.id),
            IndexPolicy::Automatic,
            false,
            |_, _| panic!("the primary-key lookup needs no secondary index"),
        )
        .unwrap();
        assert!(matches!(
            plan.strategy,
            ReadStrategy::Table {
                access: AccessStrategy::PrimaryKey(7),
                ..
            }
        ));
    }
}
