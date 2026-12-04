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

//! Binding for an explicitly named, single VALUES row.

use sql_parser::{LiteralKind, Node, UnaryOperand, decode_binary_literal};

use crate::native_catalog::{
    Access, CatalogError, Session, Table, name_matches, row_columns, unqualified_column_name,
};

pub(crate) struct Insert {
    pub table: Table,
    pub key: i64,
    pub payload: Option<Vec<u8>>,
}

pub(crate) enum InsertError {
    Catalog(CatalogError),
    Unsupported,
    UnknownColumn,
    OutOfRange,
    NullKey,
}

impl From<CatalogError> for InsertError {
    fn from(error: CatalogError) -> Self {
        Self::Catalog(error)
    }
}

pub(crate) fn bind_insert(session: &Session, statement: &Node) -> Result<Insert, InsertError> {
    use InsertError::{UnknownColumn, Unsupported};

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
    let payload = payload.literal().ok_or(Unsupported)?;
    let payload = match payload.kind {
        LiteralKind::Null => None,
        LiteralKind::String if payload.charset.is_empty() => Some(payload.text.to_vec()),
        LiteralKind::Binary if payload.charset.is_empty() =>
            Some(decode_binary_literal(payload.text, payload.binary_notation)),
        _ => return Err(Unsupported),
    };
    Ok(Insert { table, key, payload })
}

fn integer(node: &Node) -> Result<i64, InsertError> {
    let read = |node: &Node| {
        let literal = node.literal().ok_or(InsertError::Unsupported)?;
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
    i64::try_from(if negated { -value } else { value }).map_err(|_| InsertError::OutOfRange)
}

fn integer_value(kind: LiteralKind, bits: u64) -> Result<i128, InsertError> {
    match kind {
        LiteralKind::Integer => Ok(i128::from(bits as i64)),
        LiteralKind::Unsigned => Ok(i128::from(bits)),
        LiteralKind::Null => Err(InsertError::NullKey),
        _ => Err(InsertError::Unsupported),
    }
}
