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

use sql_parser::{IndexHintKind, Node, NodeKind, SampleMethod, SampleScope, query};

#[derive(Debug, Default, PartialEq)]
pub struct VectorQueryOptions {
    pub ef_search: Option<i32>,
    pub refine_k: Option<f32>,
    pub drop_ratio_search: Option<f32>,
    pub similarity: Option<f32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VectorQueryOptionError {
    InvalidArgument,
    Duplicate,
    InvalidNumber,
    RefineKOutOfRange,
    DropRatioOutOfRange,
}

pub fn approximate_query_has_valid_shape(query: query::Query<'_>) -> bool {
    !query.is_approximate()
        || (query.order().len() > 0
            && query.limit().is_some()
            && !query.sources().is_empty()
            && query.set_query().is_none())
}

pub fn bind_vector_query_options(
    query: query::Query<'_>,
) -> Result<VectorQueryOptions, VectorQueryOptionError> {
    use VectorQueryOptionError as Error;

    let mut options = VectorQueryOptions::default();
    for (name, value) in query.vector_parameters() {
        // Numeric nodes retain the exact token. An identifier's text can be unquoted
        // by the parser, so it must never be used as a numeric spelling.
        let spelling = (value.kind() == NodeKind::Number)
            .then(|| str::from_utf8(value.as_text()).ok()).flatten().unwrap_or_default();
        if name.eq_ignore_ascii_case("ef_search") {
            if options.ef_search.is_some() {
                return Err(Error::Duplicate);
            }
            let value = spelling.parse::<i32>().ok()
                .filter(|value| (1..=160_000).contains(value))
                .filter(|_| spelling.bytes().all(|byte| byte.is_ascii_digit()))
                .ok_or(Error::InvalidArgument)?;
            options.ef_search = Some(value);
        } else {
            let (target, minimum, maximum, range_error) = if name.eq_ignore_ascii_case("refine_k") {
                (&mut options.refine_k, 1.0, 1000.0, Error::RefineKOutOfRange)
            } else if name.eq_ignore_ascii_case("drop_ratio_search") {
                (&mut options.drop_ratio_search, 0.0, 0.9, Error::DropRatioOutOfRange)
            } else if name.eq_ignore_ascii_case("similarity") {
                (&mut options.similarity, 0.0, 1.0, Error::InvalidArgument)
            } else {
                return Err(Error::InvalidArgument);
            };
            if target.is_some() {
                return Err(Error::Duplicate);
            }
            let value = spelling.parse::<f64>().ok()
                .filter(|value| value.is_finite()).ok_or(Error::InvalidNumber)?;
            if !(minimum..=maximum).contains(&value) {
                return Err(range_error);
            }
            *target = Some(value as f32);
        }
    }
    Ok(options)
}

pub(crate) struct Sampling {
    pub(crate) method: SampleMethod,
    pub(crate) scope: SampleScope,
    pub(crate) percent: f64,
    pub(crate) seed: Option<i64>,
}

impl Sampling {
    pub(crate) fn seed_outside_documented_range(&self) -> bool {
        self.seed.is_some_and(|seed| seed > i64::from(u32::MAX))
    }
}

pub(crate) enum SamplingError {
    InvalidNumber,
    InvalidSeed,
    SeedOverflow,
    PercentageOutOfRange,
}

pub(crate) fn bind_sampling(syntax: &Node) -> Result<Sampling, SamplingError> {
    use sql_parser::expression::integer_literal_value;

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
pub(crate) struct QueryHints<'sql> {
    pub(crate) name: Vec<u8>,
    pub(crate) items: Vec<QueryHint<'sql>>,
    pub(crate) enable_hidden_rowid: bool,
}

pub(crate) enum QueryHint<'sql> {
    Timeout(i64),
    AccessPath(query::AccessPathHint<'sql>),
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

pub(crate) fn bind_access_path_hint(hint: &Node, maximum_length: usize) -> Option<query::AccessPathHint<'_>> {
    let mut bound = query::access_path_hint(hint)?;
    bound.query_block = bound.query_block.filter(|name| name.len() <= maximum_length);
    bound.table_query_block = bound.table_query_block.filter(|name| name.len() <= maximum_length);
    Some(bound)
}

pub(crate) fn bind_query_hints(
    hints: &[Node], maximum_length: usize, hidden_rowid_visible: bool,
    allow_stored_rowid_hint: bool,
) -> Option<QueryHints<'_>> {
    let mut items = Vec::new();
    let mut enable_hidden_rowid = false;
    for hint in hints {
        match hint.kind() {
            NodeKind::QbName => {}
            NodeKind::OptParam
                if (hidden_rowid_visible || allow_stored_rowid_hint)
                    && hint.optimizer_parameter().is_some_and(|(name, value)| {
                    name.eq_ignore_ascii_case(b"hidden_column_visible")
                        && value.kind() == NodeKind::String
                        && value.literal().is_some_and(|value| value.text.eq_ignore_ascii_case(b"true"))
                }) => { enable_hidden_rowid |= allow_stored_rowid_hint; }
            NodeKind::QueryTimeout => items.push(QueryHint::Timeout(
                sql_parser::expression::integer_literal_value(query::hint_timeout(hint)) as i64,
            )),
            _ => items.push(QueryHint::AccessPath(bind_access_path_hint(hint, maximum_length)?)),
        }
    }
    Some(QueryHints { name: query_block_name(hints, maximum_length).to_vec(), items, enable_hidden_rowid })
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
