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

use crate::BindError;

pub(crate) fn values_column_name(index: usize) -> Vec<u8> {
    format!("column_{index}").into_bytes()
}

pub(crate) struct RowLayout {
    pub width: usize,
    pub valid_rows: usize,
    pub error: Option<BindError<i32>>,
}

#[derive(Clone, Copy)]
pub(crate) enum RowTarget {
    Query,
    RowAlias(usize),
    Insert { columns: usize, mapped: usize },
}

pub(crate) fn bind_rows(
    widths: impl Iterator<Item = usize>,
    target: RowTarget,
    max_columns: usize,
) -> RowLayout {
    let mut widths = widths.peekable();
    let width = widths.peek().copied().unwrap_or(0);
    let mut valid_rows = 0;
    for count in widths {
        let error = match target {
            RowTarget::Query | RowTarget::RowAlias(_) if count == 0 => BindError::EmptyValuesRow,
            RowTarget::RowAlias(columns) if count != columns => BindError::ValuesTargetColumnCount(valid_rows + 1),
            _ if count > max_columns => BindError::TooManyValuesColumns,
            // A leading all-default row reports the width of the first nonempty row.
            RowTarget::Insert { .. } if width == 0 && count != 0 => BindError::ValuesTargetColumnCount(count),
            _ if count != width => BindError::ValuesTargetColumnCount(width),
            RowTarget::Insert { columns, mapped } if count != 0 && (columns != mapped || count != mapped) => {
                BindError::ValuesTargetColumnCount(columns)
            }
            _ => {
                valid_rows += 1;
                continue;
            }
        };
        return RowLayout { width, valid_rows, error: Some(error) };
    }
    RowLayout { width, valid_rows, error: None }
}

pub(crate) fn bind_values_table<'sql, C: crate::BindingCatalog>(
    rows: &'sql [parser::Node],
    context: crate::BindingContext<'_>,
    catalog: &C,
) -> Result<Option<(crate::BoundRelation<'sql>, Vec<crate::Column>)>, BindError<C::Error>> {
    use crate::{types::LogicalTypeId, BoundValuesColumn, Column, ColumnScope, ColumnVisibility, BoundExpr, Namespace, OperandInput};
    use parser::query::row_elements;

    let layout = bind_rows(rows.iter().map(|row| row_elements(row).len()), RowTarget::Query,
                           context.values_source_max_columns);
    if rows.is_empty() || layout.error.is_some() {
        return Ok(None);
    }
    let scope = Namespace::from_tables(&[]);
    let mut column_types: Vec<Option<BoundValuesColumn>> = vec![None; layout.width];
    let mut nullable = vec![false; layout.width];
    let mut cells = Vec::new();
    for syntax in rows {
        for (index, cell) in row_elements(syntax).iter().enumerate() {
            let Some(input @ (OperandInput::Constant(BoundExpr::SignedInteger { .. } | BoundExpr::Literal(_) | BoundExpr::Null)
                              | OperandInput::Parameter(_)))
                = OperandInput::read(cell, context) else { return Ok(None) };
            let Some(value) = input.bind(&scope, context, ColumnScope::From, catalog)? else { return Ok(None) };
            if crate::set::is_null_output(&value) {
                nullable[index] = true;
            } else {
                let Some(declaration) = value.operand_type() else {
                    return Ok(None);
                };
                if !matches!(declaration.integer_id(), Some(id) if id.is_signed_integer())
                    && !(declaration.id() == LogicalTypeId::Varchar
                        && matches!(value, BoundExpr::Literal(_)))
                {
                    return Ok(None);
                }
                if let Some(output) = &mut column_types[index] {
                    if output.column_type.id() != declaration.id()
                        || output.column_type.nullable != value.nullable()
                        || output.column_type.logical_type.collation() != declaration.collation()
                    {
                        return Ok(None);
                    }
                    output.width = output.width.widest(value.width(), declaration);
                    crate::set::widen_string(&mut output.column_type.logical_type, declaration);
                } else {
                    column_types[index] = Some(BoundValuesColumn {
                        type_cell: cells.len(),
                        column_type: ::types::ColumnDesc::new(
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
                let precision = crate::set::numeric_accuracy(declaration, column.width).0;
                column.width =
                    catalog_metadata::ColumnWidth::declared(precision, column.width.length(declaration));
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
        crate::BoundRelation::Values {
            column_types,
            cells,
            generated: None,
        },
        columns,
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_layout_preserves_the_valid_prefix_and_diagnostic_position() {
        let widths = [3, 3, 1, 5];
        let standalone = bind_rows(widths.into_iter(), RowTarget::Query, 4);
        assert_eq!((standalone.width, standalone.valid_rows), (3, 2));
        assert!(matches!(standalone.error, Some(BindError::ValuesTargetColumnCount(3))));
        let aliased = bind_rows([3, 1, 5].into_iter(), RowTarget::RowAlias(3), 4);
        assert_eq!(aliased.valid_rows, 1);
        assert!(matches!(aliased.error, Some(BindError::ValuesTargetColumnCount(2))));
        assert!(matches!(bind_rows([0].into_iter(), RowTarget::RowAlias(1), 4).error, Some(BindError::EmptyValuesRow)));
        assert!(matches!(bind_rows([5].into_iter(), RowTarget::Query, 4).error, Some(BindError::TooManyValuesColumns)));
        let valid = bind_rows([4, 4].into_iter(), RowTarget::Query, 4);
        assert_eq!((valid.width, valid.valid_rows), (4, 2));
        assert!(valid.error.is_none());
    }
    #[test]
    fn insert_rows_allow_all_defaults_and_check_mapped_target_width() {
        let target = RowTarget::Insert { columns: 3, mapped: 3 };
        let empty = bind_rows([0, 0].into_iter(), target, 4);
        assert_eq!((empty.valid_rows, empty.width), (2, 0));
        assert!(empty.error.is_none());
        let mixed = bind_rows([0, 2].into_iter(), target, 4);
        assert_eq!(mixed.valid_rows, 1);
        assert!(matches!(mixed.error, Some(BindError::ValuesTargetColumnCount(2))));
        for widths in [[3, 0], [2, 2]] {
            let invalid = bind_rows(widths.into_iter(), target, 4);
            assert!(matches!(invalid.error, Some(BindError::ValuesTargetColumnCount(3))));
        }
        let target = RowTarget::Insert { columns: 3, mapped: 2 };
        assert!(matches!(bind_rows([3].into_iter(), target, 4).error,
                         Some(BindError::ValuesTargetColumnCount(3))));
    }

}
