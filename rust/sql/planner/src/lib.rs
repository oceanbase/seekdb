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

//! Select access paths and construct executable SQL plans.

mod codegen;
mod optimizer;

pub use codegen::{ColumnDefault, LoweredQuery, LoweredWrite, LoweringError, WriteColumn};
pub use optimizer::{IndexPolicy, TableIndexes, Unsupported};

use bound_statement::{BoundQuery, BoundRelation, BoundWrite, RelationId, Source};
use physical_plan::PrimaryKeySelection;

pub fn plan_table<'sql, C: TableIndexes>(
    query: BoundQuery<'sql>, input: (C::Table, &[u64]), primary: Option<u64>,
    policy: IndexPolicy, parallel: bool, indexes: &mut C,
) -> Result<LoweredQuery<'sql, C::Table, C::Storage>, C::Error>
where
    C::Error: From<LoweringError>,
{
    let plan = optimizer::optimize_native_table(query, &input.0, primary, policy, parallel, indexes)?;
    Ok(codegen::generate(plan, [input])?)
}

pub fn plan_singleton<T, I, E: From<Unsupported> + From<LoweringError>>(
    mut query: BoundQuery<'_>,
) -> Result<LoweredQuery<'_, T, I>, E> {
    if query.set.is_some() {
        return Ok(codegen::generate_set_values(query)?);
    }
    if !query.subqueries.is_empty() {
        let [child] = std::mem::take(&mut query.subqueries).try_into().map_err(|_| Unsupported)?;
        optimizer::check_native_query(&query)?;
        return Ok(codegen::generate_scalar_subquery(query, plan_singleton::<_, _, E>(child)?)?);
    }
    optimizer::check_native_query(&query)?;
    if query.sources.single_root().is_some() || query.ann.is_some() {
        return Err(Unsupported.into());
    }
    Ok(codegen::generate_singleton(query)?)
}

pub fn plan_inline<'sql, T, I, E: From<Unsupported> + From<LoweringError>>(
    mut query: BoundQuery<'sql>,
) -> Result<LoweredQuery<'sql, T, I>, E> {
    let Some(Source::Table(RelationId(0))) = query.sources.single_root() else { return Err(Unsupported.into()) };
    let [relation] = std::mem::take(&mut query.relations).try_into()
        .map_err(|_| Unsupported)?;
    let mut definitions = std::mem::take(&mut query.common_tables);
    let child = match relation {
        BoundRelation::Derived { query, snapshot: None, hybrid_search: false, lateral: false, .. } => *query,
        BoundRelation::CommonTable { reference, .. } if reference.levels == 0 && reference.index < definitions.len() =>
            definitions.swap_remove(reference.index).query,
        _ => return Err(Unsupported.into()),
    };
    optimizer::check_native_query(&query)?;
    if query.ann.is_some() || query.approximate.is_some() {
        return Err(Unsupported.into());
    }
    Ok(codegen::generate_inline(query, plan_singleton::<_, _, E>(child)?)?)
}

pub fn plan_join<'sql, T, I, E: From<Unsupported> + From<LoweringError>>(
    query: BoundQuery<'sql>, inputs: [(T, &[u64]); 2], primary: u64,
    find_index: impl FnOnce(&T, u64, u64) -> Result<Option<I>, E>,
) -> Result<LoweredQuery<'sql, T, I>, E> {
    let plan = optimizer::optimize_join(query, primary, |key, column| {
        find_index(&inputs[1].0, key, column)
    })?;
    Ok(codegen::generate(plan, inputs)?)
}

pub fn plan_write(write: BoundWrite, columns: &[WriteColumn]) -> Result<LoweredWrite, LoweringError> {
    let selection = match &write {
        BoundWrite::Insert(_) => PrimaryKeySelection::Full,
        BoundWrite::Update { filter, .. } | BoundWrite::Delete { filter } => {
            optimizer::primary_access(filter, columns.first().map(|column| column.id))
        }
    };
    codegen::generate_write(write, columns, selection)
}
