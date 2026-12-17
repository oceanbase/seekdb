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

use std::{borrow::Cow, collections::HashSet};

use parser::{LoadFormatKind, Node, NodeKind};

/// Explicit byte separators override the executor's CSV defaults.
#[derive(Default)]
pub struct LoadFileFormat {
    pub separators: Vec<(LoadFormatKind, Vec<u8>)>,
    pub optionally_enclosed: bool,
    pub non_ascii: bool,
}

impl LoadFileFormat {
    pub fn bind(statement: &Node, no_default_escape: bool) -> Option<Self> {
        use LoadFormatKind as Kind;
        let mut format = Self::default();
        if no_default_escape {
            format.separators.push((Kind::Escaped, Vec::new()));
        }
        for option in statement.load_format_options()? {
            let bytes = crate::output::file_literal_bytes(&option.value.literal()?);
            let kind = if option.kind == Kind::OptionallyEnclosed {
                format.optionally_enclosed = true;
                Kind::Enclosed
            } else {
                option.kind
            };
            if let Some((_, previous)) = format.separators.iter_mut().find(|(key, _)| *key == kind) {
                *previous = bytes;
            } else {
                format.separators.push((kind, bytes));
            }
        }
        for (kind, bytes) in &format.separators {
            let limit = if matches!(*kind, Kind::Escaped | Kind::Enclosed) { 1 } else { 50 };
            if bytes.len() > limit { return None; }
            format.non_ascii |= !bytes.is_ascii();
        }
        Some(format)
    }
}

#[derive(Default)]
pub struct BoundLoadHints<'sql> {
    pub timeout: i64,
    pub parallel_threads: i64,
    pub batch_size: i64,
    pub batch_buffer: Option<&'sql [u8]>,
    pub log_level: Option<&'sql [u8]>,
    pub gather_statistics: bool,
    pub no_gather_statistics: bool,
    pub warnings: Vec<LoadHintWarning>,
}

pub enum LoadHintWarning {
    TimeoutTruncated,
    InvalidLogLevel(i32),
    Unused(NodeKind),
}

pub fn bind_load_hints(
    nodes: &[Node],
    maximum_timeout: i64,
    validate_log_level: impl Fn(&[u8]) -> Result<(), i32>,
) -> BoundLoadHints<'_> {
    use parser::LoadHint;
    let mut hints = BoundLoadHints::default();
    for node in nodes {
        match node.load_hint() {
            LoadHint::Timeout(value) => {
                if value > maximum_timeout {
                    hints.warnings.push(LoadHintWarning::TimeoutTruncated);
                }
                hints.timeout = value.min(maximum_timeout);
            }
            LoadHint::LogLevel(level) if !level.eq_ignore_ascii_case(b"disabled") => {
                match validate_log_level(level) {
                    Ok(()) => hints.log_level = Some(level),
                    Err(code) => hints.warnings.push(LoadHintWarning::InvalidLogLevel(code)),
                }
            }
            LoadHint::BatchSize(size, buffer) => {
                hints.batch_size = size;
                if buffer.is_some() {
                    hints.batch_buffer = buffer;
                }
            }
            LoadHint::Parallel(degree) => hints.parallel_threads = degree,
            LoadHint::GatherStatistics(true) => hints.gather_statistics = true,
            LoadHint::GatherStatistics(false) => hints.no_gather_statistics = true,
            LoadHint::Unused(kind) => hints.warnings.push(LoadHintWarning::Unused(kind)),
            LoadHint::Ignored | LoadHint::LogLevel(_) => {}
        }
    }
    hints
}

pub struct LoadColumn<'a> {
    pub id: u64,
    pub name: &'a [u8],
    pub hidden: bool,
    pub invisible: bool,
    pub virtual_generated: bool,
}

pub struct LoadColumnIdentity {
    pub id: u64,
    pub hidden: bool,
    pub generated: bool,
}

/// Reads column identities from the target snapshot and applies its identifier rules.
pub trait LoadNames {
    fn find_column(&self, name: &[u8]) -> Option<LoadColumnIdentity>;
    fn fold_qualifier(&self, name: &[u8]) -> Vec<u8>;
    fn qualifier_matches(&self, qualifier: &[u8], schema: &[u8]) -> bool;
}

#[derive(Clone, Copy)]
pub struct LoadFieldScope<'a> {
    pub qualifier: &'a [u8],
    pub lowercase_qualifiers: bool,
    pub include_hidden: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum BoundLoadField<'a> {
    Column { id: u64, name: &'a [u8] },
    Variable(&'a [u8]),
    Ignored,
}

#[derive(Debug, PartialEq, Eq)]
pub struct BoundLoadColumn<'a> {
    pub id: u64,
    pub name: &'a [u8],
}

#[derive(Debug, PartialEq, Eq)]
pub enum LoadFieldError<'a> {
    MalformedField,
    EmptyColumnName,
    UnknownColumn,
    UnknownQualifiedColumn(Vec<u8>),
    DuplicateColumn(&'a [u8]),
    GeneratedAssignment(&'a [u8]),
}

pub fn bind_load_fields<'a>(
    inputs: &'a [Node],
    scope: LoadFieldScope<'a>,
    columns: &[LoadColumn<'a>],
    names: &impl LoadNames,
) -> Result<Vec<BoundLoadField<'a>>, LoadFieldError<'a>> {
    if inputs.is_empty() {
        let fields = columns
            .iter()
            .filter(|column| !column.hidden && !column.invisible)
            .map(|column| {
                if column.virtual_generated {
                    BoundLoadField::Ignored
                } else {
                    BoundLoadField::Column {
                        id: column.id,
                        name: column.name,
                    }
                }
            })
            .collect();
        return Ok(fields);
    }
    let mut fields = Vec::with_capacity(inputs.len());
    let mut assigned = HashSet::new();
    for input in inputs {
        if input.kind() == NodeKind::UserVariable {
            fields.push(BoundLoadField::Variable(input.as_text()));
            continue;
        }
        // LOAD DATA's input-list qualifiers currently match the target schema.
        let (column, name) = bind_column(input, scope, names, |part, schema| {
            names.qualifier_matches(part, schema)
        })?;
        if !assigned.insert(column.id) {
            return Err(LoadFieldError::DuplicateColumn(name));
        }
        fields.push(BoundLoadField::Column {
            id: column.id,
            name,
        });
    }
    Ok(fields)
}

pub fn bind_load_assignment_target<'a>(
    target: &'a Node,
    scope: LoadFieldScope<'_>,
    names: &impl LoadNames,
) -> Result<BoundLoadColumn<'a>, LoadFieldError<'a>> {
    // SET follows the existing exact comparison against the table name.
    let (column, name) = bind_column(target, scope, names, |part, table| part == table)?;
    if column.generated {
        return Err(LoadFieldError::GeneratedAssignment(name));
    }
    Ok(BoundLoadColumn {
        id: column.id,
        name,
    })
}

fn bind_column<'a>(
    input: &'a Node,
    scope: LoadFieldScope<'_>,
    names: &impl LoadNames,
    matches: impl Fn(&[u8], &[u8]) -> bool,
) -> Result<(LoadColumnIdentity, &'a [u8]), LoadFieldError<'a>> {
    let Some((name, qualifiers)) = input.column_path().and_then(<[_]>::split_last) else {
        return Err(LoadFieldError::MalformedField);
    };
    let name = name.as_text();
    let qualifiers: Vec<_> = qualifiers
        .iter()
        .map(|part| {
            let name = part.as_text();
            if scope.lowercase_qualifiers && !name.is_empty() {
                Cow::Owned(names.fold_qualifier(name))
            } else {
                Cow::Borrowed(name)
            }
        })
        .collect();
    if qualifiers
        .iter()
        .any(|part| !part.is_empty() && !matches(part, scope.qualifier))
    {
        let mut qualified = Vec::new();
        if qualifiers.last().is_some_and(|part| !part.is_empty()) {
            for part in qualifiers.iter().filter(|part| !part.is_empty()) {
                qualified.extend_from_slice(part);
                qualified.push(b'.');
            }
        }
        qualified.extend_from_slice(name);
        return Err(LoadFieldError::UnknownQualifiedColumn(qualified));
    }
    if name.is_empty() {
        return Err(LoadFieldError::EmptyColumnName);
    }
    let column = names
        .find_column(name)
        .filter(|column| scope.include_hidden || !column.hidden || column.generated)
        .ok_or(LoadFieldError::UnknownColumn)?;
    Ok((column, name))
}
