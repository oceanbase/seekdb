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

//! Assign input slots and lower optimized SQL reads to physical operators.

mod program;
pub use program::{Lowering, ProgramError};

use physical_plan::{
    AnnSearch, FulltextSearch, IndexJoin, PhysicalQuery, Projection, ReadOperator, ReadSource, SortKey, Sum,
    TableAccess,
};
use row_data::{ColumnDesc, RowLayout};
use bound_statement::{AggregateFunction, Expression, BoundQuery, Predicate};
use super::optimizer::{AccessStrategy, OptimizedQuery, ReadStrategy};
use sql_types::column::{ScalarType, BINARY_COLLATION, UTF8MB4_GENERAL_CI};
use sql_types::{
    BinaryStringType, DecimalType, CharacterType, CollationCoercibility, IntegerType, IntegerWidth, SqlType,
    TextCollation, TextType,
};

pub struct GeneratedQuery<'sql, T, I> {
    pub root: PhysicalQuery<T, I>,
    pub projection: Vec<bound_statement::OutputColumn<'sql>>,
}

pub(super) fn generate<'sql, T, I, const N: usize>(
    plan: OptimizedQuery<'sql, I>,
    inputs: [(T, &[u64]); N],
) -> Result<GeneratedQuery<'sql, T, I>, ProgramError> {
    let mut inputs = inputs.map(Some);
    let mut take_input = |bound_statement::RelationId(relation)| {
        inputs
            .get_mut(relation)
            .and_then(Option::take)
            .ok_or(ProgramError::Unsupported)
    };
    let lookup_columns;
    let (input, lowering, conditions) = match plan.strategy {
        ReadStrategy::Table { relation, access } => {
            let (table, ids) = take_input(relation)?;
            let ids = if let AccessStrategy::Ann { output, .. } | AccessStrategy::Fulltext { output, .. } = &access {
                lookup_columns = [*output];
                &lookup_columns[..]
            } else {
                ids
            };
            let access = match access {
                AccessStrategy::Base(access) => TableAccess::Base(access),
                AccessStrategy::Index { storage, value } => TableAccess::Index { storage, value },
                AccessStrategy::ParallelScan => TableAccess::ParallelScan,
                AccessStrategy::Fulltext { index, matched, output } => TableAccess::Fulltext(FulltextSearch {
                    index_id: index.id,
                    index_version: index.version,
                    output_column: output,
                    index_name: index.name,
                    search: matched.search,
                }),
                AccessStrategy::Ann { index, order, output } => TableAccess::Ann(AnnSearch {
                    index_id: index.id,
                    index_version: index.version,
                    output_column: output,
                    index_name: index.name,
                    vector: order.vector,
                    ef_search: order.ef_search,
                }),
            };
            (
                ReadSource::Table { table, access },
                Lowering::new(ids),
                &[][..],
            )
        }
        ReadStrategy::IndexNestedLoop {
            outer_key,
            inner,
            index,
            conditions,
        } => {
            let (outer, outer_slots) = take_input(outer_key.relation)?;
            let (inner, inner_slots) = take_input(inner)?;
            let outer_slot = outer_slots
                .iter()
                .position(|id| *id == outer_key.id)
                .ok_or(ProgramError::Unsupported)?;
            let input = IndexJoin {
                outer,
                inner,
                outer_slot,
                index,
            };
            let Some(bound_statement::Source::Join { conditions, .. }) =
                plan.query.sources.get(conditions)
            else {
                return Err(ProgramError::Unsupported);
            };
            (
                ReadSource::Join(input),
                Lowering::join(outer_slots, inner_slots),
                conditions.as_slice(),
            )
        }
    };
    let root = project_query(&plan.query, lowering, conditions, input)?;
    Ok(GeneratedQuery {
        root,
        projection: plan.query.projection,
    })
}

pub(super) fn generate_singleton<T, I>(
    query: BoundQuery<'_>,
) -> Result<GeneratedQuery<'_, T, I>, ProgramError> {
    let root = project_query(&query, Lowering::new(&[]), &[], ReadSource::Singleton)?;
    Ok(GeneratedQuery { root, projection: query.projection })
}

fn project_query<T, I>(
    query: &BoundQuery<'_>,
    mut lowering: Lowering<'_>,
    join_conditions: &[Predicate],
    input: ReadSource<T, I>,
) -> Result<PhysicalQuery<T, I>, ProgramError> {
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
    let mut output = Vec::with_capacity(query.projection.len());
    let mut operators = Vec::new();
    let mut sums = Vec::new();
    for item in &query.projection {
        let descriptor = output_column(&item.expression)?;
        output.push(descriptor);
        let expression = match &item.expression {
            Expression::Aggregate(aggregate) => {
                let [argument] = aggregate.arguments.as_slice() else {
                    return Err(ProgramError::Unsupported);
                };
                let SqlType::Decimal(ty) = descriptor.ty else {
                    return Err(ProgramError::Unsupported);
                };
                if aggregate.function != AggregateFunction::Sum || aggregate.distinct
                    || !aggregate.order.is_empty() || !matches!(output_column(argument)?.ty, SqlType::Integer(_))
                {
                    return Err(ProgramError::Unsupported);
                }
                sums.push(Sum { slot: slots.len(), ty });
                argument
            }
            expression => expression,
        };
        columns.push(output_column(expression)?);
        let slot = if matches!(expression, Expression::Parameter(_)) {
            lowering.assignment(expression, descriptor.ty)?
        } else {
            lowering.expression(expression)?
        };
        slots.push(slot);
    }
    if !sums.is_empty() {
        if sums.len() != slots.len() || !query.order.is_empty() || query.options.distinct {
            return Err(ProgramError::Unsupported);
        }
        operators.push(ReadOperator::Sum(sums));
    }
    let ordered_ann = matches!(&input, ReadSource::Table { access: TableAccess::Ann(_), .. });
    if !ordered_ann && (!query.order.is_empty() || query.options.distinct) {
        let mut keys = Vec::new();
        for order in &query.order {
            let projected = match &order.expression {
                Expression::OutputColumn { index, .. } if *index < output.len() => Some(*index),
                expression => query.projection.iter().position(|item| item.expression == *expression),
            };
            let slot = if let Some(slot) = projected {
                slot
            } else {
                if query.options.distinct {
                    return Err(ProgramError::Unsupported);
                }
                let slot = slots.len();
                slots.push(lowering.expression(&order.expression)?);
                columns.push(output_column(&order.expression)?);
                slot
            };
            keys.push(SortKey { slot, descending: order.descending, nulls_first: order.nulls_first });
        }
        if query.options.distinct {
            for slot in 0..output.len() {
                if !keys.iter().any(|key| key.slot == slot) {
                    keys.push(SortKey { slot, descending: false, nulls_first: true });
                }
            }
            operators.push(ReadOperator::Sort(keys.clone()));
            operators.push(ReadOperator::Distinct(keys));
        } else {
            operators.push(ReadOperator::Sort(keys));
        }
    }
    if count != u64::MAX {
        operators.push(ReadOperator::Limit(count));
    }
    Ok(PhysicalQuery {
        input,
        project: Projection {
            expressions: lowering.finish()?,
            filter,
            projection: slots,
            output: RowLayout::new(columns),
        },
        operators,
        output: RowLayout::new(output),
    })
}

fn output_column(expression: &Expression) -> Result<ColumnDesc, ProgramError> {
    let signed = SqlType::Integer(IntegerType::Signed(IntegerWidth::Bits64));
    let unsigned = SqlType::Integer(IntegerType::Unsigned(IntegerWidth::Bits64));
    let result = |ty, nullable| Ok(ColumnDesc { ty, nullable });
    let ty = match expression {
        Expression::Column(column) => column.ty(),
        Expression::Literal(literal) => literal.ty,
        Expression::Aggregate(aggregate) => aggregate.ty.ok_or(ProgramError::Unsupported)?,
        Expression::Arithmetic(arithmetic) => arithmetic.ty.ok_or(ProgramError::Unsupported)?,
        Expression::SignedInteger { .. } | Expression::Boolean(_) => return result(signed, false),
        Expression::UnsignedInteger { .. } => return result(unsigned, false),
        Expression::Predicate(_) | Expression::Negate(_) => return result(signed, true),
        Expression::Null => return result(SqlType::Null, true),
        Expression::Parameter(_) => return result(SqlType::Varbinary(BinaryStringType {
            max_bytes: u32::from(u16::MAX),
            coercibility: CollationCoercibility::Coercible,
        }), true),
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
        ScalarType::Decimal => SqlType::Decimal(DecimalType::new(
            u8::try_from(ty.precision).map_err(|_| ProgramError::Unsupported)?,
            u8::try_from(ty.scale).map_err(|_| ProgramError::Unsupported)?,
        ).map_err(|_| ProgramError::Unsupported)?),
        ScalarType::Character | ScalarType::Varchar if ty.collation == UTF8MB4_GENERAL_CI => {
            let text = CharacterType {
                max_chars: ty.length as u32,
                text: TextType::utf8mb4(TextCollation::Utf8mb4GeneralCi, coercibility),
            };
            if ty.scalar == ScalarType::Character {
                SqlType::Char(text)
            } else {
                SqlType::Varchar(text)
            }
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

mod write;
pub use write::{generate_write, ColumnDefault, WriteColumn};

#[cfg(test)]
mod tests {
    use bound_statement::{ColumnRef, Comparison, Expression, Predicate, RelationId, ValueRef};
    use sql_types::column::{ColumnType, ScalarType, UTF8MB4_GENERAL_CI};
    use row_data::Value;
    use super::Lowering;
    use sql_types::{TextCollation, TextType, CollationCoercibility};

    #[test]
    fn shared_scalar_program_filters_text_and_projects_by_physical_id() {
        let text = |id| {
            Expression::Column(ValueRef::Column(ColumnRef {
                relation: RelationId(0), id, generated: false,
                ty: ColumnType {
                    scalar: ScalarType::Varchar, nullable: true, precision: -1, scale: -1,
                    length: 20, length_in_characters: true, collation: UTF8MB4_GENERAL_CI,
                },
            }))
        };
        let text_type = TextType::utf8mb4(TextCollation::Utf8mb4GeneralCi, CollationCoercibility::Implicit);
        let mut compiler = Lowering::new(&[19, 21, 16]);
        let equivalent = compiler.predicate(&Predicate::Compare {
            operator: Comparison::Equal, left: text(16), right: text(21),
        }).unwrap();
        let projection = compiler.expression(&text(16)).unwrap();
        let program = compiler.finish().unwrap();
        let row = [Value::Signed(5), Value::Text(b"e"[..].into(), text_type),
            Value::Text("É ".as_bytes().into(), text_type)];
        assert_eq!(program.evaluate(equivalent, &row).unwrap().truth(), Ok(row_data::Truth::True));
        assert_eq!(program.evaluate(projection, &row).unwrap(), row[2]);
    }
}
