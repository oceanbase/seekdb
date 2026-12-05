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

//! Binding for one native row write.

use sql_parser::{BinaryOperator, LiteralKind, Node, UnaryOperand, decode_binary_literal};

use crate::native_bridge::ffi::NativeColumnType;

use crate::native_catalog::{
    Access, CatalogError, Session, Table, name_matches, point_layout, row_columns, unqualified_column_name,
};

pub(crate) enum Operation {
    Insert(i64),
    Update(Option<i64>),
}

pub(crate) struct Write {
    pub table: Table,
    pub operation: Operation,
    pub layout: crate::native_bridge::ffi::NativePointLayout,
    pub payload: Option<Vec<u8>>,
}

pub(crate) enum WriteBindError {
    Catalog(CatalogError),
    Unsupported,
    UnknownColumn,
    OutOfRange,
    NullKey,
}

impl From<CatalogError> for WriteBindError {
    fn from(error: CatalogError) -> Self {
        Self::Catalog(error)
    }
}

pub(crate) fn bind_insert(session: &Session, statement: &Node) -> Result<Write, WriteBindError> {
    use WriteBindError::{UnknownColumn, Unsupported};

    let (source, names) = statement.plain_values_target().ok_or(Unsupported)?;
    let [first_name, second_name] = names else {
        return Err(Unsupported);
    };
    let first_name = unqualified_column_name(first_name).ok_or(Unsupported)?;
    let second_name = unqualified_column_name(second_name).ok_or(Unsupported)?;
    let mut values = statement.insert_value_rows().ok_or(Unsupported)?;
    if values.len() != 1 {
        return Err(Unsupported);
    }
    let [first, second] = values.next().ok_or(Unsupported)? else {
        return Err(Unsupported);
    };

    let mut catalog = session.catalog()?;
    let table = catalog.resolve(source.database.map(Node::as_text), source.name.as_text(), Access::Insert)?;
    let columns = catalog.columns(&table)?;
    let (key_column, payload_column) = row_columns(&columns).ok_or(Unsupported)?;
    let matches = |name, expected| name_matches(false, name, expected);
    let (key, payload) = if matches(first_name, &key_column.name) && matches(second_name, &payload_column.name) {
        (first, second)
    } else if matches(second_name, &key_column.name) && matches(first_name, &payload_column.name) {
        (second, first)
    } else {
        return Err(UnknownColumn);
    };
    let key = integer(key)?;
    Ok(Write { table, layout: point_layout(key_column, payload_column), operation: Operation::Insert(key), payload: binary_payload(payload)? })
}

pub(crate) fn bind_update(session: &Session, statement: &Node) -> Result<Write, WriteBindError> {
    use WriteBindError::{UnknownColumn, Unsupported};

    let query = statement.as_update().ok_or(Unsupported)?;
    if !query.has_only_source_assignments_filter() {
        return Err(Unsupported);
    }
    let [source] = query.sources() else {
        return Err(Unsupported);
    };
    let source = source.as_named_table().filter(|source| source.alias.is_none()).ok_or(Unsupported)?;
    let mut assignments = query.assignments();
    if assignments.len() != 1 {
        return Err(Unsupported);
    }
    let (assignment, payload) = assignments.next().ok_or(Unsupported)?;
    let assignment = unqualified_column_name(assignment).ok_or(Unsupported)?;
    let (BinaryOperator::Equal, left, right) =
        query.filter().and_then(Node::binary_expression).ok_or(Unsupported)?
    else {
        return Err(Unsupported);
    };
    let (key_name, key_expression) = match (unqualified_column_name(left), unqualified_column_name(right)) {
        (Some(name), None) => (name, right),
        (None, Some(name)) => (name, left),
        _ => return Err(Unsupported),
    };

    let mut catalog = session.catalog()?;
    let table = catalog.resolve(source.database.map(Node::as_text), source.name.as_text(), Access::Update)?;
    let columns = catalog.columns(&table)?;
    let (key_column, payload_column) = row_columns(&columns).ok_or(Unsupported)?;
    if !name_matches(false, key_name, &key_column.name) || !name_matches(false, assignment, &payload_column.name) {
        if !columns.iter().any(|column| name_matches(false, key_name, &column.name))
            || !columns.iter().any(|column| name_matches(false, assignment, &column.name))
        {
            return Err(UnknownColumn);
        }
        return Err(Unsupported);
    }
    let key = match integer(key_expression) {
        Ok(key) => Some(key).filter(|key| {
            key_column.data_type != NativeColumnType::Signed32 || i32::try_from(*key).is_ok()
        }),
        Err(WriteBindError::NullKey | WriteBindError::OutOfRange) => None,
        Err(error) => return Err(error),
    };
    Ok(Write { table, layout: point_layout(key_column, payload_column), operation: Operation::Update(key), payload: binary_payload(payload)? })
}

fn binary_payload(expression: &Node) -> Result<Option<Vec<u8>>, WriteBindError> {
    use WriteBindError::Unsupported;
    let payload = expression.literal().ok_or(Unsupported)?;
    let payload = match payload.kind {
        LiteralKind::Null => None,
        LiteralKind::String if payload.charset.is_empty() => Some(payload.text.to_vec()),
        LiteralKind::Binary if payload.charset.is_empty() =>
            Some(decode_binary_literal(payload.text, payload.binary_notation)),
        _ => return Err(Unsupported),
    };
    Ok(payload)
}

fn integer(node: &Node) -> Result<i64, WriteBindError> {
    let read = |node: &Node| {
        let literal = node.literal().ok_or(WriteBindError::Unsupported)?;
        integer_value(literal.kind, literal.integer)
    };
    let (value, negated) = if let Some(signs) = node.numeric_signs() {
        let value = match signs.operand {
            UnaryOperand::Resolve(node) => read(node)?,
            UnaryOperand::MinimumInteger(_) => i128::from(i64::MIN),
            UnaryOperand::Literal { kind, integer, .. } => integer_value(kind, integer)?,
        };
        (value, signs.negations % 2 == 1)
    } else {
        (read(node)?, false)
    };
    i64::try_from(if negated { -value } else { value }).map_err(|_| WriteBindError::OutOfRange)
}

fn integer_value(kind: LiteralKind, bits: u64) -> Result<i128, WriteBindError> {
    match kind {
        LiteralKind::Integer => Ok(i128::from(bits as i64)),
        LiteralKind::Unsigned => Ok(i128::from(bits)),
        LiteralKind::Null => Err(WriteBindError::NullKey),
        _ => Err(WriteBindError::Unsupported),
    }
}
