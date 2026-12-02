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
    rows: &'sql [sql_parser::Node],
    context: crate::QueryContext<'_>,
    catalog: &C,
) -> Result<Option<(crate::BoundRelation<'sql>, Vec<crate::Column>)>, BindError<C::Error>> {
    use crate::{types::ScalarType, Column, ColumnScope, ColumnVisibility, Expression, Namespace, OperandInput};
    use sql_parser::query::row_elements;

    let layout = bind_rows(rows.iter().map(|row| row_elements(row).len()), RowTarget::Query,
                           context.values_source_max_columns);
    if rows.is_empty() || layout.error.is_some() {
        return Ok(None);
    }
    let scope = Namespace::from_tables(&[]);
    let mut columns: Vec<Column> = Vec::with_capacity(layout.width);
    let mut cells = Vec::new();
    for (row, syntax) in rows.iter().enumerate() {
        for (index, cell) in row_elements(syntax).iter().enumerate() {
            let Some(input @ (OperandInput::Constant(Expression::SignedInteger { .. } | Expression::Literal(_))
                              | OperandInput::Parameter(_)))
                = OperandInput::read(cell, context) else { return Ok(None) };
            let Some(value) = input.bind(&scope, context, ColumnScope::From, catalog)? else { return Ok(None) };
            let Some(ty) = value.scalar_type() else { return Ok(None) };
            if !matches!(ty.scalar, ScalarType::Integer(sql_types::IntegerType::Signed(_)))
                && !(ty.scalar == ScalarType::Varchar && matches!(value, Expression::Literal(_)))
            {
                return Ok(None);
            }
            if row == 0 {
                columns.push(Column {
                    id: index as u64, name: values_column_name(index),
                    visibility: ColumnVisibility::Visible, not_null_for_read: !ty.nullable, generated: false, ty,
                });
            } else {
                let output = &mut columns[index].ty;
                if ty != (crate::ColumnType { precision: ty.precision, length: ty.length, ..*output }) {
                    return Ok(None);
                }
                output.precision = output.precision.max(ty.precision);
                output.length = output.length.max(ty.length);
            }
            cells.push(value);
        }
    }
    if rows.len() > 1 {
        for column in &mut columns {
            if column.ty.scalar.integer().is_some() {
                column.ty.precision = crate::set::numeric_accuracy(column.ty).0;
            }
        }
    }
    let column_types = columns.iter().map(|column| column.ty).collect();
    Ok(Some((crate::BoundRelation::Values { column_types, cells }, columns)))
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
