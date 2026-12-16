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
    use crate::{
        Column, ColumnScope, ColumnVisibility, Expr, Namespace, OperandInput, ValuesColumn,
    };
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
            let input = match OperandInput::read(cell, context) {
                Some(
                    value @ (OperandInput::Constant(
                        Expr::SignedInteger { .. } | Expr::Literal(_) | Expr::Null,
                    )
                    | OperandInput::Parameter(_)),
                ) => value,
                Some(
                    value @ OperandInput::Constant(Expr::UnsignedInteger { .. } | Expr::Boolean(_)),
                ) if context.catalog_types => value,
                _ => return Ok(None),
            };
            let Some(value) = input.bind(&scope, context, ColumnScope::From, catalog)? else { return Ok(None) };
            if context.catalog_types {
                cells.push(value);
                continue;
            }
            if crate::set::is_null_output(&value) {
                nullable[index] = true;
            } else {
                let Some(declaration) = value.operand_type() else {
                    return Ok(None);
                };
                if !declaration.is_signed_integer()
                    && !(declaration.is_varchar() && matches!(value, Expr::Literal(_)))
                {
                    return Ok(None);
                }
                if let Some(output) = &mut column_types[index] {
                    let current = &mut output.column_type.logical_type;
                    if output.column_type.nullable != value.nullable()
                        || current.collation() != declaration.collation()
                    {
                        return Ok(None);
                    }
                    if !query::same_comparison_type(current, declaration) {
                        if !current.is_signed_integer() || !declaration.is_signed_integer() {
                            return Ok(None);
                        }
                        let Some(merged) = query::common_result_type(Some(current.clone()), Some(declaration.clone()))
                        else { return Ok(None) };
                        if merged != *current {
                            output.type_cell = cells.len();
                            *current = merged;
                        }
                    }
                    output.width = output.width.widest(value.width(), current);
                    crate::set::widen_string(current, declaration);
                } else {
                    column_types[index] = Some(ValuesColumn {
                        type_cell: cells.len(),
                        column_type: ::sql_types::ColumnDesc::new(
                            declaration.clone(),
                            value.nullable(),
                        ),
                        width: value.width(),
                    });
                }
            }
            cells.push(value);
        }
    }
    if let Some(builtins) = catalog.builtins() {
        for (index, column) in column_types.iter_mut().enumerate() {
            let values = cells.iter_mut().skip(index).step_by(width);
            *column = Some(ValuesColumn {
                type_cell: index,
                column_type: crate::overload::common(builtins, values, "VALUES")?,
                width: catalog_types::ColumnWidth::Default,
            });
        }
    }
    let Some(mut column_types) = column_types.into_iter().collect::<Option<Vec<_>>>() else {
        return Ok(None);
    };
    let columns = column_types
        .iter_mut()
        .zip(nullable)
        .enumerate()
        .map(|(index, (column, nullable))| {
            column.column_type.nullable |= nullable;
            if rows.len() > 1 && column.column_type.logical_type.is_integer() {
                let declaration = &column.column_type.logical_type;
                // Literal VALUES rows without catalog inference use a full
                // signed display width independently of the chosen SQL type.
                let precision = if !context.catalog_types
                    && matches!(cells[column.type_cell], Expr::SignedInteger { .. })
                {
                    crate::types::integer_display_precision(::sql_types::IntegerWidth::I64)
                } else {
                    crate::set::numeric_accuracy(declaration, column.width).0
                };
                column.width =
                    catalog_types::ColumnWidth::declared(precision, column.width.length(declaration));
            }
            Column {
                id: index as u64,
                name: values_column_name(index),
                visibility: ColumnVisibility::Visible,
                not_null_for_read: !column.column_type.nullable,
                auto_increment: false,
                generated: false,
                width: column.width,
                column_type: column.column_type.clone(),
            }
        })
        .collect();
    Ok(Some((
        crate::RangeTableEntry::Values {
            column_types,
            cells,
            generated: None,
        },
        columns,
    )))
}
