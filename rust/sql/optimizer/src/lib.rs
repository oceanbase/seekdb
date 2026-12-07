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

//! Choose a physical table access from bound equality predicates and eligible indexes.

use physical_plan::{
    IndexJoin, LimitPlan, PhysicalQuery, ProjectPlan, Projection, ReadSource, RowSelection,
    TableAccess,
};
use row_data::{ColumnDesc, RowLayout, Value};
use sql_binding::native_program::{Lowering, ProgramError};
use sql_binding::{BoundQuery, Comparison, Expression, Predicate, RelationId, Source};
use sql_logical_plan::{ColumnRef, LiteralForm, ValueRef};
use sql_types::column::{ScalarType, BINARY_COLLATION, UTF8MB4_GENERAL_CI};
use sql_types::{
    BinaryStringType, CharacterType, CollationCoercibility, IntegerType, IntegerWidth, SqlType,
    TextCollation, TextType,
};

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
) -> Result<Option<TableAccess<I>>, E> {
    let base = base_access(filter, base_key);
    if matches!(base, RowSelection::PrimaryKey(_)) && matches!(policy, IndexPolicy::Automatic) {
        return Ok(Some(TableAccess::Base(base)));
    }
    if let Some(key) = base_key {
        if let Some((storage, value)) = find_index(key)? {
            return Ok(Some(TableAccess::Index { storage, value }));
        }
    }
    Ok(match policy {
        IndexPolicy::ForceIndex => None,
        IndexPolicy::ExcludePrimary => Some(TableAccess::Base(RowSelection::Full)),
        IndexPolicy::Automatic | IndexPolicy::AllowPrimary => Some(TableAccess::Base(base)),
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

pub fn base_access(filter: &[Predicate], key_id: Option<u64>) -> RowSelection {
    let key = key_id.and_then(|id| {
        equalities(filter, id).find_map(|(_, expression)| match expression {
            Expression::SignedInteger { value, .. } => Some(*value),
            _ => None,
        })
    });
    key.map_or(RowSelection::Full, RowSelection::PrimaryKey)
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

pub fn plan_table<T, I, E: From<ProgramError>>(
    query: &BoundQuery<'_>,
    table: T,
    slots: &[u64],
    primary_key: Option<u64>,
    policy: IndexPolicy,
    parallel: bool,
    find_index: impl FnOnce(&T, u64) -> Result<Option<(I, Value)>, E>,
) -> Result<PhysicalQuery<T, I>, E> {
    if !matches!(
        query.sources.single_root(),
        Some(Source::Table(RelationId(0)))
    ) {
        return Err(ProgramError::Unsupported.into());
    }
    let access = match read_access(&query.filter, primary_key, policy, |key| {
        find_index(&table, key)
    })? {
        Some(TableAccess::Base(RowSelection::Full)) if parallel => TableAccess::ParallelScan,
        Some(access) => access,
        None => return Err(ProgramError::Unsupported.into()),
    };
    project_query(
        query,
        Lowering::new(slots),
        &[],
        ReadSource::Table { table, access },
    )
    .map_err(Into::into)
}

pub fn plan_join<T, I, E: From<ProgramError>>(
    query: &BoundQuery<'_>,
    [outer, inner]: [T; 2],
    [outer_slots, inner_slots]: [&[u64]; 2],
    find_index: impl FnOnce(&T, u64, u64) -> Result<Option<I>, E>,
) -> Result<PhysicalQuery<T, I>, E> {
    let Some(Source::Join {
        kind,
        left,
        right,
        conditions,
        keys,
    }) = query.sources.single_root()
    else {
        return Err(ProgramError::Unsupported.into());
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
        return Err(ProgramError::Unsupported.into());
    }
    let [Predicate::Compare {
        operator: Comparison::Equal,
        left: Expression::Column(ValueRef::Column(left)),
        right: Expression::Column(ValueRef::Column(right)),
    }] = conditions.as_slice()
    else {
        return Err(ProgramError::Unsupported.into());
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
        return Err(ProgramError::Unsupported.into());
    }
    let outer_slot = outer_slots
        .iter()
        .position(|id| *id == outer_key.id)
        .ok_or(ProgramError::Unsupported)?;
    let primary_key = *inner_slots.first().ok_or(ProgramError::Unsupported)?;
    let index = find_index(&inner, primary_key, inner_key.id)?.ok_or(ProgramError::Unsupported)?;
    let input = IndexJoin {
        outer,
        inner,
        outer_slot,
        index,
    };
    project_query(
        query,
        Lowering::join(outer_slots, inner_slots),
        conditions,
        ReadSource::Join(input),
    )
    .map_err(Into::into)
}

fn project_query<I>(
    query: &BoundQuery<'_>,
    mut lowering: Lowering<'_>,
    join_conditions: &[Predicate],
    input: I,
) -> Result<LimitPlan<ProjectPlan<I>>, ProgramError> {
    let count = match &query.limit {
        None => u64::MAX,
        Some(limit) if limit.offset.is_none() => match &limit.count.expression {
            Expression::SignedInteger { value, .. } => {
                u64::try_from(*value).map_err(|_| ProgramError::Unsupported)?
            }
            Expression::UnsignedInteger { value, .. } => *value,
            _ => return Err(ProgramError::Unsupported),
        },
        _ => return Err(ProgramError::Unsupported),
    };
    let filter = join_conditions
        .iter()
        .chain(&query.filter)
        .map(|p| lowering.predicate(p))
        .collect::<Result<_, _>>()?;
    let mut slots = Vec::with_capacity(query.projection.len());
    let mut columns = Vec::with_capacity(query.projection.len());
    for item in &query.projection {
        columns.push(output_column(&item.expression)?);
        slots.push(lowering.expression(&item.expression)?);
    }
    let project = Projection {
        expressions: lowering.finish()?,
        filter,
        projection: slots,
        output: RowLayout::new(columns),
    };
    Ok(LimitPlan {
        count,
        input: ProjectPlan { input, project },
    })
}

fn output_column(expression: &Expression) -> Result<ColumnDesc, ProgramError> {
    let signed = SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits64));
    let unsigned = SqlType::Integer(IntegerType::Unsigned(IntegerWidth::Bits64));
    let result = |ty, nullable| Ok(ColumnDesc { ty, nullable });
    let ty = match expression {
        Expression::Column(column) => column.ty(),
        Expression::Literal(literal) => literal.ty,
        Expression::Arithmetic(arithmetic) => arithmetic.ty.ok_or(ProgramError::Unsupported)?,
        Expression::SignedInteger { .. } | Expression::Boolean(_) => return result(signed, false),
        Expression::UnsignedInteger { .. } => return result(unsigned, false),
        Expression::Predicate(_) | Expression::Negate(_) => return result(signed, true),
        Expression::Null => return result(SqlType::Null, true),
        _ => return Err(ProgramError::Unsupported),
    };
    let coercibility = if matches!(expression, Expression::Literal(_)) {
        CollationCoercibility::Coercible
    } else {
        CollationCoercibility::Implicit
    };
    let logical = match ty.scalar {
        ScalarType::Integer(IntegerType::Signed(width)) => {
            SqlType::Integer(IntegerType::Signed(width))
        }
        ScalarType::Varchar if ty.collation == UTF8MB4_GENERAL_CI => {
            SqlType::Varchar(CharacterType {
                max_chars: ty.length as u32,
                text: TextType::utf8mb4(TextCollation::Utf8mb4GeneralCi, coercibility),
            })
        }
        ScalarType::Varchar if ty.collation == BINARY_COLLATION => {
            SqlType::Varbinary(BinaryStringType {
                max_bytes: ty.length as u32,
                coercibility,
            })
        }
        _ => return Err(ProgramError::Unsupported),
    };
    result(logical, ty.nullable)
}
