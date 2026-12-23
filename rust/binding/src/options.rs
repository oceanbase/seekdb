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

use parser::{IndexHintKind, Node, NodeKind, query};

use ::query::{AccessPathHint, AccessPathKind};
pub use ::query::{Sampling, TableIndexHints, QueryHints, QueryHint, SelectOptions};

pub(crate) enum SamplingError {
    InvalidNumber,
    InvalidSeed,
    SeedOverflow,
    PercentageOutOfRange,
}

pub(crate) fn bind_sampling(syntax: &Node) -> Result<Sampling, SamplingError> {
    use parser::expression::integer_literal_value;

    let clause = query::sampling_clause(syntax);
    let percent = match clause.percent.kind() {
        NodeKind::SampleInt | NodeKind::Uint => integer_literal_value(clause.percent) as f64,
        _ => std::str::from_utf8(clause.percent.as_text()).ok()
            .and_then(|text| text.parse::<f64>().ok())
            .ok_or(SamplingError::InvalidNumber)?,
    };
    let seed = clause.seed.map(|node| {
        if !matches!(node.kind(), NodeKind::Int | NodeKind::Uint | NodeKind::SampleInt) {
            return Err(SamplingError::InvalidSeed);
        }
        i64::try_from(integer_literal_value(node)).map_err(|_| SamplingError::SeedOverflow)
    }).transpose()?;
    if !(0.000001..100.0).contains(&percent) {
        return Err(SamplingError::PercentageOutOfRange);
    }
    Ok(Sampling { method: clause.method, scope: clause.scope, percent, seed })
}

pub(crate) fn bind_table_index_hints(hints: &[Node]) -> Option<TableIndexHints<'_>> {
    let first = hints.first()?;
    Some(TableIndexHints {
        exclude: query::index_hint_kind(first) == IndexHintKind::Ignore,
        force: query::index_hint_kind(first) == IndexHintKind::Force,
        multiple: hints.len() > 1,
        names: query::index_hint_names(first).iter().map(Node::as_text).collect(),
    })
}

pub(crate) fn query_block_name(hints: &[Node], maximum_length: usize) -> &[u8] {
    let mut names = hints.iter()
        .filter(|hint| hint.kind() == NodeKind::QbName)
        .map(|hint| parser::query::hint_query_block(hint).as_text())
        .filter(|name| !name.is_empty() && name.len() <= maximum_length);
    match (names.next(), names.next()) {
        (Some(name), None) => name,
        _ => &[],
    }
}

fn bind_access_path_hint(hint: &Node, maximum_length: usize) -> Option<AccessPathHint<'_>> {
    let syntax = query::access_path_hint(hint)?;
    let kind = match syntax.kind {
        NodeKind::FullScan => AccessPathKind::FullScan,
        NodeKind::UseDas => AccessPathKind::UseDas,
        NodeKind::NoUseDas => AccessPathKind::NoUseDas,
        NodeKind::IndexScan => AccessPathKind::IndexScan,
        NodeKind::NoIndex => AccessPathKind::NoIndex,
        NodeKind::IndexAsc => AccessPathKind::IndexAsc,
        NodeKind::IndexDesc => AccessPathKind::IndexDesc,
        _ => return None,
    };
    Some(AccessPathHint {
        kind,
        query_block: syntax.query_block.filter(|name| name.len() <= maximum_length),
        table_query_block: syntax.table_query_block.filter(|name| name.len() <= maximum_length),
        schema: syntax.schema,
        table: syntax.table,
        index: syntax.index,
    })
}

pub(crate) fn bind_query_hints(
    hints: &[Node], maximum_length: usize, hidden_rowid_visible: bool,
    allow_stored_rowid_hint: bool, native_parallel_hint: bool,
) -> Option<QueryHints<'_>> {
    let mut items = Vec::new();
    let mut enable_hidden_rowid = false;
    for hint in hints {
        match hint.kind() {
            NodeKind::QbName => {}
            NodeKind::Parallel if native_parallel_hint && hint.explicit_parallel_hint_degree() == Some(2) => {}
            NodeKind::OptParam
                if (hidden_rowid_visible || allow_stored_rowid_hint)
                    && hint.optimizer_parameter().is_some_and(|(name, value)| {
                    name.eq_ignore_ascii_case(b"hidden_column_visible")
                        && value.kind() == NodeKind::String
                        && value.literal().is_some_and(|value| value.text.eq_ignore_ascii_case(b"true"))
                }) => { enable_hidden_rowid |= allow_stored_rowid_hint; }
            NodeKind::QueryTimeout => items.push(QueryHint::Timeout(
                parser::expression::integer_literal_value(query::hint_timeout(hint)) as i64,
            )),
            _ => items.push(QueryHint::AccessPath(bind_access_path_hint(hint, maximum_length)?)),
        }
    }
    Some(QueryHints { name: query_block_name(hints, maximum_length).to_vec(), items, enable_hidden_rowid, from_collapse_limit: None })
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
            NodeKind::Distinct if options.distinct => return Err(SelectOptionError::ConflictingQuantifiers),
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
