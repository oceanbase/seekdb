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

use sql_parser::{Node, NodeKind};

use crate::update::AssignmentInput;
use crate::{
    AssignmentValue, BindError, BindingCatalog, BoundAssignment, BoundRelation, BoundTable, Column,
    ColumnScope, ColumnType, Namespace, OperandInput, QueryContext, ScopedTable, bind_relations,
    column_named, ordinary_identifier,
};

pub struct BoundInsert<'sql, E> {
    pub relation: BoundTable<'sql>,
    pub explicit_columns: bool,
    pub columns: Vec<WriteColumn>,
    pub source: Option<BoundInsertSource<E>>,
}

pub enum BoundInsertSource<E> {
    Rows(InsertRows<E>),
    Assignments(InsertAssignments<E>),
}

pub struct InsertAssignments<E> {
    pub assignments: Vec<BoundAssignment>,
    pub error: Option<BindError<E>>,
}

pub struct WriteColumn {
    pub id: u64,
    pub ty: ColumnType,
}

pub struct InsertRows<E> {
    /// Positions in the user-supplied target order, with generated columns last.
    pub column_order: Vec<usize>,
    pub rows: Vec<InsertRow<E>>,
}

pub enum InsertRow<E> {
    Defaults,
    Values(Vec<AssignmentValue>),
    /// Materialize the preceding values before reporting the first row error.
    Error {
        prefix: Vec<AssignmentValue>,
        error: BindError<E>,
    },
}

pub(crate) fn bind_insert<'sql, C: BindingCatalog>(
    syntax: &'sql Node,
    context: QueryContext<'_>,
    catalog: &C,
) -> Result<Option<BoundInsert<'sql, C::Error>>, BindError<C::Error>> {
    let Some((target, columns)) = syntax.simple_insert_target() else {
        return Ok(None);
    };
    let Some(explicit_columns) = columns
        .iter()
        .map(|column| match column.column_path()? {
            [name] if ordinary_identifier(name.as_text()) && !name.as_text().starts_with(b"__") => {
                Some(name.as_text())
            }
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    let Some(mut tables) = bind_relations([target], context, catalog)? else {
        return Ok(None);
    };
    let table = &tables[0];
    if table.has_triggers {
        return Ok(None);
    }

    if let Some(input) = syntax.insert_set_assignments() {
        let source =
            bind_assignments(input, table, context, catalog).map(BoundInsertSource::Assignments);
        return Ok(Some(BoundInsert {
            relation: tables.pop().expect("one INSERT target").into_write_target(),
            explicit_columns: false,
            columns: Vec::new(),
            source,
        }));
    }

    let explicit = !explicit_columns.is_empty();
    let columns = if explicit {
        let mut seen = std::collections::HashSet::with_capacity(explicit_columns.len());
        explicit_columns
            .iter()
            .map(|name| {
                let column = column_named(&table.columns, name).ok_or_else(|| {
                    BindError::UnknownColumn(name.to_vec(), ColumnScope::FieldList)
                })?;
                if !seen.insert(column.id) {
                    return Err(BindError::DuplicateWriteColumn(column.name.clone()));
                }
                Ok(column)
            })
            .collect::<Result<Vec<_>, _>>()?
    } else {
        table
            .columns
            .iter()
            .filter(|column| column.star_visible)
            .collect()
    };
    let source = syntax
        .insert_value_rows()
        .and_then(|rows| bind_rows(rows, table, &columns, explicit, context, catalog))
        .map(BoundInsertSource::Rows);
    let columns = columns
        .into_iter()
        .map(|column| WriteColumn {
            id: column.id,
            ty: column.ty,
        })
        .collect();
    Ok(Some(BoundInsert {
        relation: tables.pop().expect("one INSERT target").into_write_target(),
        explicit_columns: explicit,
        columns,
        source,
    }))
}

fn bind_assignments<'sql, C: BindingCatalog>(
    input: impl ExactSizeIterator<Item = (&'sql Node, &'sql Node)>,
    table: &ScopedTable<'sql>,
    context: QueryContext<'_>,
    catalog: &C,
) -> Option<InsertAssignments<C::Error>> {
    let scope = Namespace::from_tables(std::slice::from_ref(table));
    let mut assignments = Vec::with_capacity(input.len());
    for (target, value) in input {
        let input = AssignmentInput::read(target, value, context)?;
        if input
            .value
            .as_ref()
            .is_some_and(|value| !is_insert_scalar(value))
        {
            return None;
        }
        match input.bind(&scope, context, catalog) {
            Ok(Some(assignment)) => assignments.push(assignment),
            Ok(None) => return None,
            Err(error) => {
                return Some(InsertAssignments {
                    assignments,
                    error: Some(error),
                });
            }
        }
    }
    Some(InsertAssignments {
        assignments,
        error: None,
    })
}

fn bind_rows<'sql, C: BindingCatalog>(
    input: impl ExactSizeIterator<Item = &'sql [Node]>,
    table: &ScopedTable<'sql>,
    columns: &[&Column],
    explicit: bool,
    context: QueryContext<'_>,
    catalog: &C,
) -> Option<InsertRows<C::Error>> {
    let BoundRelation::Table(target) = &table.relation else {
        unreachable!("a named INSERT target resolves to a catalog table");
    };
    let scope = Namespace::from_tables(std::slice::from_ref(table));
    let column_order: Vec<_> = [false, true]
        .into_iter()
        .flat_map(|generated| {
            columns
                .iter()
                .enumerate()
                .filter(move |(_, column)| column.generated == generated)
                .map(|(index, _)| index)
        })
        .collect();
    let mut rows = Vec::with_capacity(input.len());
    let mut first_empty = false;
    for (index, values) in input.enumerate() {
        let empty = values.is_empty();
        if index == 0 {
            first_empty = empty;
        }
        let width_error = || BindError::ValuesTargetColumnCount(index + 1);
        let row = if empty {
            if explicit || !first_empty {
                InsertRow::Error {
                    prefix: Vec::new(),
                    error: width_error(),
                }
            } else {
                InsertRow::Defaults
            }
        } else if values.len() != columns.len() {
            InsertRow::Error {
                prefix: Vec::new(),
                error: width_error(),
            }
        } else {
            let mut prefix = Vec::with_capacity(columns.len());
            let mut error = None;
            for &position in &column_order {
                let value = &values[position];
                let column = columns[position];
                if value.kind() == NodeKind::Default {
                    prefix.push(AssignmentValue::Default);
                    continue;
                }
                let operand = OperandInput::read(value, context)?;
                if !is_insert_scalar(&operand) {
                    return None;
                }
                match operand.bind(&scope, context, ColumnScope::FieldList, catalog) {
                    Ok(Some(_)) if column.generated => {
                        error = Some(BindError::GeneratedValuesTarget {
                            table: target.name.clone(),
                            column: column.name.clone(),
                        });
                        break;
                    }
                    Ok(Some(value)) => prefix.push(AssignmentValue::Scalar(value)),
                    Ok(None) => return None,
                    Err(diagnostic) => {
                        error = Some(diagnostic);
                        break;
                    }
                }
            }
            if first_empty {
                error = error.or_else(|| Some(width_error()));
            }
            match error {
                Some(error) => InsertRow::Error { prefix, error },
                None => InsertRow::Values(prefix),
            }
        };
        let has_error = matches!(row, InsertRow::Error { .. });
        rows.push(row);
        if has_error {
            break;
        }
    }
    Some(InsertRows { column_order, rows })
}

fn is_insert_scalar(operand: &OperandInput<'_>) -> bool {
    match operand {
        OperandInput::Constant(_) | OperandInput::Parameter(_) | OperandInput::Column(_) => true,
        OperandInput::Arithmetic(_, operands) => operands.iter().all(is_insert_scalar),
        _ => false,
    }
}
