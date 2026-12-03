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

use sql_parser::{IndexHintKind, Node, NodeKind, query};

pub(crate) struct TableIndexHints<'sql> {
    pub(crate) exclude: bool,
    pub(crate) names: Vec<&'sql [u8]>,
}

pub(crate) fn bind_table_index_hints(hints: &[Node]) -> Option<TableIndexHints<'_>> {
    let first = hints.first()?;
    Some(TableIndexHints {
        exclude: query::index_hint_kind(first) == IndexHintKind::Ignore,
        names: query::index_hint_names(first).iter().map(Node::as_text).collect(),
    })
}

#[derive(Default)]
pub(crate) struct QueryHints {
    pub(crate) name: Vec<u8>,
    pub(crate) timeouts: Vec<i64>,
}

pub(crate) fn query_block_name(hints: &[Node], maximum_length: usize) -> &[u8] {
    let mut names = hints.iter()
        .filter(|hint| hint.kind() == NodeKind::QbName)
        .map(|hint| sql_parser::query::hint_query_block(hint).as_text())
        .filter(|name| !name.is_empty() && name.len() <= maximum_length);
    match (names.next(), names.next()) {
        (Some(name), None) => name,
        _ => &[],
    }
}

pub(crate) fn bind_query_hints(hints: &[Node], maximum_length: usize) -> Option<QueryHints> {
    let mut timeouts = Vec::new();
    for hint in hints {
        match hint.kind() {
            NodeKind::QbName => {}
            NodeKind::QueryTimeout => timeouts.push(
                sql_parser::expression::integer_literal_value(sql_parser::query::hint_timeout(hint)) as i64,
            ),
            _ => return None,
        }
    }
    Some(QueryHints { name: query_block_name(hints, maximum_length).to_vec(), timeouts })
}

#[derive(Default)]
pub struct SelectOptions {
    pub distinct: bool,
    pub straight_join: bool,
    pub calc_found_rows: bool,
}

#[derive(Debug)]
pub enum SelectOptionError {
    ConflictingQuantifiers,
    MisplacedFoundRows,
}

pub fn bind_select_options(
    syntax: &[Node],
    allow_found_rows: bool,
) -> Result<SelectOptions, SelectOptionError> {
    let mut options = SelectOptions::default();
    let mut all = false;
    for node in syntax {
        match node.kind() {
            NodeKind::Distinct => options.distinct = true,
            NodeKind::All => all = true,
            NodeKind::StraightJoin => options.straight_join = true,
            NodeKind::FoundRows if allow_found_rows && !options.calc_found_rows => {
                options.calc_found_rows = true;
            }
            NodeKind::FoundRows => return Err(SelectOptionError::MisplacedFoundRows),
            _ => (),
        }
    }
    if all && options.distinct {
        return Err(SelectOptionError::ConflictingQuantifiers);
    }
    Ok(options)
}
