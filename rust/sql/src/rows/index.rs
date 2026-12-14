// Copyright (c) 2025 OceanBase.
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

use std::sync::Arc;

use super::{Column, QueryError, SqlType, Table, Value};

#[derive(Clone)]
pub(crate) struct IndexPlan {
    pub(crate) lookup: u64,
    parts: Vec<Part>,
}

#[derive(Clone)]
enum Part {
    Column(usize),
    Expression(Arc<scalar::PhysicalExpr>),
}

impl IndexPlan {
    pub(crate) fn bind(index: &crate::compiler::CreateIndex<'_>, table: &Table) -> Result<Self, QueryError> {
        if let [part] = index.keys.as_slice() {
            if let Some(name) = part.plain_name {
                if let Ok(lookup) = table.index_column(name, index.unique) {
                    return Ok(Self {
                        lookup,
                        parts: Vec::new(),
                    });
                }
            }
        }
        if table.routing.is_some() || (index.unique && table.hash_slot.is_some()) {
            return Err(QueryError::Unsupported);
        }
        Self::compile(index, &table.columns, |_, _| {})
    }

    fn compile(
        index: &crate::compiler::CreateIndex<'_>,
        columns: &[Column],
        mut visit: impl FnMut(&parser::IndexColumnSyntax<'_>, SqlType),
    ) -> Result<Self, QueryError> {
        let mut parts = Vec::with_capacity(index.keys.len());
        for key in &index.keys {
            let (ty, part) = if let Some(name) = key.plain_name {
                let slot = columns
                    .iter()
                    .position(|column| catalog_metadata::name_matches(false, &column.name, name))
                    .ok_or(QueryError::Unsupported)?;
                let ty = columns[slot]
                    .ty
                    .sql_type(sql_types::CollationCoercibility::Implicit)
                    .ok_or(QueryError::Unsupported)?;
                (ty, Part::Column(slot))
            } else {
                let (ty, expr) = crate::compiler::compile_index_expression(key.expression, columns)
                    .ok_or(QueryError::Unsupported)?;
                (ty, Part::Expression(expr))
            };
            if !matches!(
                ty,
                SqlType::Integer(_)
                    | SqlType::Floating(_)
                    | SqlType::Varchar(_)
                    | SqlType::Char(_)
                    | SqlType::Text(_)
                    | SqlType::Domain(sql_types::DomainType::Name)
            ) {
                return Err(QueryError::Unsupported);
            }
            visit(key, ty);
            parts.push(part);
        }
        Ok(Self { lookup: 0, parts })
    }

    pub(super) fn load(
        indexes: &[native_catalog::relation::Index],
        columns: &[Column],
    ) -> Result<Vec<Self>, QueryError> {
        indexes
            .iter()
            .map(|index| {
                if index.definition.is_empty() {
                    return Ok(Self {
                        lookup: index.column,
                        parts: Vec::new(),
                    });
                }
                Self::restore(index, columns, |_, _| {})
            })
            .collect()
    }

    fn restore(
        index: &native_catalog::relation::Index,
        columns: &[Column],
        visit: impl FnMut(&parser::IndexColumnSyntax<'_>, SqlType),
    ) -> Result<Self, QueryError> {
        let sql = crate::compiler::parse_statement(
            &index.definition,
            crate::compiler::StackBounds {
                low: 0,
                high: usize::MAX,
            },
            crate::compiler::CompileSettings::postgres(),
        )
        .map_err(|_| QueryError::InvalidRow)?;
        let crate::compiler::Statement::Ddl {
            command: crate::compiler::DdlStatement::CreateIndex(create),
            ..
        } = sql.classify::<QueryError>().map_err(QueryError::plan)?
        else {
            return Err(QueryError::InvalidRow);
        };
        Self::compile(&create, columns, visit)
    }

    pub(super) fn encode(
        &self,
        table: &Table,
        unique: bool,
        primary: &[u8],
        row: &[Value],
    ) -> Result<Option<Vec<u8>>, QueryError> {
        if self.parts.is_empty() {
            return table.index_key(self.lookup, unique, primary, row);
        }
        let mut encoded = Vec::new();
        for part in &self.parts {
            let computed;
            let value = match part {
                Part::Column(slot) => row.get(*slot).ok_or(QueryError::InvalidRow)?,
                Part::Expression(expr) => {
                    computed = expr.evaluate(row).map_err(QueryError::Evaluation)?;
                    &computed
                }
            };
            if matches!(value, Value::Null) {
                if unique {
                    return Ok(None);
                }
                encoded.push(1);
                continue;
            }
            encoded.push(0);
            match value {
                Value::Signed(n) => encoded.extend_from_slice(&super::key(*n)),
                Value::Float32(n) => encoded.extend_from_slice(&float_key(f64::from(*n))),
                Value::Float64(n) => encoded.extend_from_slice(&float_key(*n)),
                Value::Text(bytes, _) => {
                    // Escape embedded zero so variable-width parts are prefix-free.
                    for &byte in bytes.iter() {
                        encoded.push(byte);
                        if byte == 0 {
                            encoded.push(255);
                        }
                    }
                    encoded.extend_from_slice(&[0, 0]);
                }
                _ => return Err(QueryError::InvalidRow),
            }
        }
        if !unique {
            encoded.extend_from_slice(primary);
        }
        Ok(Some(encoded))
    }
}

fn float_key(value: f64) -> [u8; 8] {
    let bits = if value == 0.0 {
        0
    } else if value.is_nan() {
        f64::NAN.to_bits()
    } else {
        value.to_bits()
    };
    let sign = 1u64 << 63;
    (if bits & sign == 0 { bits ^ sign } else { !bits }).to_be_bytes()
}

pub(crate) fn find_index(
    instance: &crate::RowStore,
    snapshot: &engine::Snapshot,
    database: &str,
    name: &str,
) -> Result<Option<(native_catalog::relation::CatalogTable, native_catalog::relation::Index)>, QueryError> {
    let mut found = None;
    for mut owner in instance
        .list_tables(snapshot, database)
        .map_err(QueryError::catalog)?
    {
        if let Some(slot) = owner
            .table
            .indexes
            .iter()
            .position(|index| index.name == name.as_bytes())
        {
            if found.is_some() {
                return Err(QueryError::semantic(
                    "42725",
                    format!("index name {name:?} is ambiguous"),
                ));
            }
            let index = owner.table.indexes.swap_remove(slot);
            found = Some((owner, index));
        }
    }
    Ok(found)
}

pub(crate) struct IndexAttribute {
    pub name: String,
    pub ty: SqlType,
    pub expression: Option<String>,
}

pub(crate) fn index_attributes(
    table: &native_catalog::relation::Table,
    index: &native_catalog::relation::Index,
) -> Result<Vec<IndexAttribute>, QueryError> {
    let sql = crate::compiler::parse_statement(
        &table.definition,
        crate::compiler::StackBounds {
            low: 0,
            high: usize::MAX,
        },
        crate::compiler::CompileSettings::postgres(),
    )
    .map_err(|_| QueryError::InvalidRow)?;
    let crate::compiler::Statement::Ddl {
        command: crate::compiler::DdlStatement::CreateTable(create),
        ..
    } = sql.classify::<QueryError>().map_err(QueryError::plan)?
    else {
        return Err(QueryError::InvalidRow);
    };
    let bound = create
        .bind_elements_for_storage::<()>(true)
        .map_err(|_| QueryError::InvalidRow)?;
    let columns = Table::layout_for(bound.columns)?.columns;
    if index.definition.is_empty() {
        let col = columns
            .iter()
            .find(|col| col.id == index.column)
            .ok_or(QueryError::InvalidRow)?;
        let ty = col
            .ty
            .sql_type(sql_types::CollationCoercibility::Implicit)
            .ok_or(QueryError::InvalidRow)?;
        return Ok(vec![IndexAttribute {
            name: String::from_utf8_lossy(&col.name).into_owned(),
            ty,
            expression: None,
        }]);
    }
    let mut attrs = Vec::new();
    let mut ordinal = 0;
    IndexPlan::restore(index, &columns, |key, ty| {
        let (name, expression) = if let Some(name) = key.plain_name {
            (String::from_utf8_lossy(name).into_owned(), None)
        } else {
            let span = key.expression.span();
            let source = String::from_utf8_lossy(&index.definition[span.start..span.end]);
            let name = if ordinal == 0 {
                "expr".to_owned()
            } else {
                format!("expr{ordinal}")
            };
            ordinal += 1;
            (name, Some(format!("({})", source.trim())))
        };
        attrs.push(IndexAttribute { name, ty, expression });
    })?;
    Ok(attrs)
}
