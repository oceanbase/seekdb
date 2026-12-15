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

pub(crate) fn values_column_name(index: usize) -> Vec<u8> {
    format!("column_{index}").into_bytes()
}

pub(crate) fn bind_values_table<'sql, C: crate::BindingCatalog>(
    rows: &'sql [parser::Node],
    context: crate::BindingContext<'_>,
    catalog: &C,
) -> error::Result<Option<(crate::RangeTableEntry<'sql>, Vec<crate::Column>)>> {
    use crate::{types::ScalarType, ValuesColumn, Column, ColumnScope, ColumnVisibility, Expr, Namespace, OperandInput};
    use parser::query::row_elements;

    // Check the whole shape before binding any cell. Unsupported sources
    // must not report an error from a partially bound expression.
    let Some((first, rest)) = rows.split_first() else { return Ok(None) };
    let width = row_elements(first).len();
    if width == 0 || width > context.values_source_max_columns
        || rest.iter().any(|row| row_elements(row).len() != width)
    {
        return Ok(None);
    }
    let scope = Namespace::from_tables(&[]);
    let mut column_types: Vec<Option<ValuesColumn>> = vec![None; width];
    let mut nullable = vec![false; width];
    let mut cells = Vec::new();
    for syntax in rows {
        for (index, cell) in row_elements(syntax).iter().enumerate() {
            let Some(input @ (OperandInput::Constant(Expr::SignedInteger { .. } | Expr::Literal(_) | Expr::Null)
                              | OperandInput::Parameter(_)))
                = OperandInput::read(cell, context) else { return Ok(None) };
            let Some(value) = input.bind(&scope, context, ColumnScope::From, catalog)? else { return Ok(None) };
            if crate::set::is_null_output(&value) {
                nullable[index] = true;
            } else {
                let Some(ty) = value.scalar_type() else { return Ok(None) };
                if !matches!(ty.scalar, ScalarType::Integer(sql_types::IntegerType::Signed(_)))
                    && !(ty.scalar == ScalarType::Varchar && matches!(value, Expr::Literal(_)))
                {
                    return Ok(None);
                }
                let output = column_types[index].get_or_insert(ValuesColumn { type_cell: cells.len(), ty });
                if ty != (crate::ColumnType { precision: ty.precision, length: ty.length, ..output.ty }) {
                    return Ok(None);
                }
                output.ty.precision = output.ty.precision.max(ty.precision);
                output.ty.length = output.ty.length.max(ty.length);
            }
            cells.push(value);
        }
    }
    let Some(mut column_types) = column_types.into_iter().collect::<Option<Vec<_>>>() else { return Ok(None) };
    let columns = column_types.iter_mut().zip(nullable).enumerate().map(|(index, (column, nullable))| {
        column.ty.nullable |= nullable;
        if rows.len() > 1 && column.ty.scalar.integer().is_some() {
            column.ty.precision = crate::set::numeric_accuracy(column.ty).0;
        }
        Column {
            logical_type: cells[column.type_cell].logical_type(),
            id: index as u64, name: values_column_name(index), visibility: ColumnVisibility::Visible,
            not_null_for_read: !column.ty.nullable, auto_increment: false, generated: false, ty: column.ty,
        }
    }).collect();
    Ok(Some((crate::RangeTableEntry::Values { column_types, cells, generated: None }, columns)))
}
