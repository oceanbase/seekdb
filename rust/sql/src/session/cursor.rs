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

//! Transaction-local, forward-only cursors. The locking read retains the
//! original projection while positioned writes use the locked row's key.
use super::{ObjectNames, Reply, Session};
use parser::Node;
use sql_error::{Diagnostic, SqlState};
use values::ScalarValue;

struct Position {
    relation: catalog::Oid,
    column: String,
    slot: usize,
}

pub(super) struct Cursor {
    columns: Vec<crate::SelectColumn>,
    rows: std::vec::IntoIter<Vec<ScalarValue>>,
    position: Option<Position>,
    current: Option<i64>,
}

fn missing(name: &str) -> error::Error {
    Diagnostic::error(SqlState::INVALID_CURSOR_NAME, format!(r#"cursor "{name}" does not exist"#)).into()
}

impl Session {
    fn cursor_table(&self, sources: &[Node]) -> error::Result<catalog::Relation> {
        let [source] = sources else { return Err(sql_error::unsupported()) };
        let table = source.as_named_query_table().ok_or_else(sql_error::unsupported)?;
        self.read_access()?.table(crate::TableReference {
            name: table.name.as_text(), schema: table.schema.map(Node::as_text),
        })
    }

    pub(super) fn cursor(
        &mut self, command: &Node, source: &[u8],
        emit: &mut impl FnMut(&[crate::SelectColumn], Vec<Vec<ScalarValue>>, ObjectNames<'_>) -> error::Result<()>,
    ) -> error::Result<Reply> {
        let name = std::str::from_utf8(command.as_text())?;
        if let Some(node) = command.cursor_query() {
            if self.active.is_none() {
                return Err(Diagnostic::error(SqlState::NO_ACTIVE_SQL_TRANSACTION,
                    "DECLARE CURSOR can only be used in transaction blocks").into());
            }
            if self.cursors.contains_key(name) {
                return Err(Diagnostic::error(SqlState::DUPLICATE_CURSOR,
                    format!(r#"cursor "{name}" already exists"#)).into());
            }
            let query = crate::QuerySource { node, source, settings: self.compile_settings() };
            let mut columns = Vec::new();
            let mut rows = Vec::new();
            self.read(query, None, None, &mut |fields, batch, _| {
                if columns.is_empty() { columns.extend_from_slice(fields); }
                rows.extend(batch);
                Ok(())
            })?;
            let mut position = None;
            if node.contains_query_lock() {
                let select = node.as_query().ok_or_else(sql_error::unsupported)?;
                let table = self.cursor_table(select.sources())?;
                let codec = table.codec();
                let key = if table.primary_name.is_some() {
                    Some(codec.primary_slot())
                } else {
                    table.indexes().iter().find(|index| index.primary)
                        .and_then(|index| table.index_target(index.oid).ok())
                        .and_then(|target| table.unique_key(target.tablet)?.1)
                        .and_then(|slots| match slots.as_slice() { [slot] => Some(*slot), _ => None })
                };
                if let Some(slot) = key.filter(|_| !table.has_descendants()) {
                    let key = &codec.columns()[slot];
                    if let Some(slot) = columns.iter().position(|c|
                        !c.computed && (c.original_name == key.name || (c.original_name.is_empty() && c.name == key.name))) {
                        position = Some(Position {
                            relation: table.oid(), column: String::from_utf8(key.name.clone())?, slot,
                        });
                    }
                }
            }
            self.cursors.insert(name.into(), Cursor {
                columns, rows: rows.into_iter(), position, current: None,
            });
            Ok(Reply::Command("DECLARE CURSOR", None))
        } else if let Some(count) = command.fetch_count() {
            let cursor = self.cursors.get_mut(name).ok_or_else(|| missing(name))?;
            let count = usize::try_from(count).unwrap_or(usize::MAX);
            let rows = cursor.rows.by_ref().take(count).collect::<Vec<_>>();
            if count > 0 {
                cursor.current = if rows.len() == count {
                    cursor.position.as_ref().and_then(|p| rows.last()?.get(p.slot)?.as_i64().ok().flatten())
                } else { None };
            }
            emit(&cursor.columns, rows, ObjectNames(None))?;
            Ok(Reply::Rows)
        } else {
            self.cursors.remove(name).ok_or_else(|| missing(name))?;
            Ok(Reply::Command("CLOSE CURSOR", None))
        }
    }

    pub(super) fn positioned_write(&self, node: &Node) -> error::Result<Option<Node>> {
        let Some(name) = node.current_of() else { return Ok(None) };
        let name = std::str::from_utf8(name)?;
        let cursor = self.cursors.get(name).ok_or_else(|| missing(name))?;
        let sources = node.as_update().map(|u| u.sources())
            .or_else(|| node.as_delete().map(|d| d.sources())).ok_or_else(sql_error::unsupported)?;
        let table = self.cursor_table(sources)?;
        let Some(key) = cursor.position.as_ref().filter(|p| p.relation == table.oid()) else {
            return Err(Diagnostic::error(SqlState::INVALID_CURSOR_STATE,
                format!(r#"cursor "{name}" is not a simply updatable scan of table "{}""#, table.name)).into());
        };
        let value = cursor.current.ok_or_else(|| Diagnostic::error(SqlState::INVALID_CURSOR_STATE,
            format!(r#"cursor "{name}" is not positioned on a row"#)))?;
        node.positioned_write(&key.column, value).map(Some).ok_or_else(sql_error::unsupported)
    }
}
