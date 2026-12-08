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

use sql_parser::{Node, NodeKind, Span, TableRowFormat};

#[derive(Clone, Copy)]
pub(crate) struct Context {
    pub create_table: bool,
    pub alter_table: bool,
    pub index: bool,
    pub user_table: bool,
    pub has_session: bool,
    pub pctfree_limit: i32,
    pub lob_threshold_max: i64,
}

#[derive(Clone, Copy)]
pub(crate) enum Effect<'a> {
    SemistructEncoding,
    ProgressiveMerge,
    MicroIndex,
    Parallel,
    BlockSize,
    TabletSize,
    PctFree,
    AutoIncrementCache,
    AutoIncrement(u64),
    Comment(&'a [u8]),
    LobThreshold,
    ReadOnly,
    Organization,
    EngineWarning(&'a [u8]),
    Compression(&'a [u8]),
    RowFormat(TableRowFormat),
    TableMode(TableMode),
}

#[derive(Clone, Copy)]
pub(crate) enum TableMode {
    Normal,
    Queuing,
    Moderate,
    Super,
    Extreme,
}

pub(crate) enum Error<'a> {
    UnsignedRequired,
    InvalidArgument(&'a [u8]),
    Unsupported(&'static str),
    InvalidEngine(Span),
    InvalidAutoIncrement,
    UnsupportedTableMode(&'a [u8]),
    BlockSize,
    InvalidConfig,
    NotAllowed,
    ParseSql,
    Unexpected,
}

pub(crate) fn compressor_name<'a>(
    name: &[u8],
    available: impl IntoIterator<Item = &'a [u8]>,
) -> Option<&'a [u8]> {
    available
        .into_iter()
        .find(|candidate| candidate.eq_ignore_ascii_case(name))
}

pub(crate) fn trim_sql_space(name: &[u8]) -> &[u8] {
    let is_non_space = |byte: &u8| !matches!(byte, b' ' | b'\t'..=b'\r');
    match (
        name.iter().position(is_non_space),
        name.iter().rposition(is_non_space),
    ) {
        (Some(start), Some(end)) => &name[start..=end],
        _ => &[],
    }
}

impl TableMode {
    fn from_name(name: &[u8]) -> Option<Self> {
        [
            (b"normal".as_slice(), Self::Normal),
            (b"queuing".as_slice(), Self::Queuing),
            (b"moderate".as_slice(), Self::Moderate),
            (b"super".as_slice(), Self::Super),
            (b"extreme".as_slice(), Self::Extreme),
        ]
        .into_iter()
        .find_map(|(spelling, mode)| spelling.eq_ignore_ascii_case(name).then_some(mode))
    }
}

pub(crate) type Binding<'a> = Result<Option<(Effect<'a>, i64)>, Error<'a>>;

pub(crate) fn bind_shared(node: &Node) -> Binding<'_> {
    use NodeKind as Kind;
    let value = node.numeric_table_option().map_or(0, |(raw, _)| raw as i64);
    let effect = match node.kind() {
        Kind::Parallel if value <= 0 => {
            return Err(Error::InvalidArgument(b"positive parallel degree"));
        }
        Kind::Parallel => Effect::Parallel,
        Kind::BlockSize if !(1024..=1_048_576).contains(&value) => return Err(Error::BlockSize),
        Kind::BlockSize => Effect::BlockSize,
        Kind::ColumnComment => {
            let text = node.table_option_comment().ok_or(Error::Unexpected)?;
            Effect::Comment(text)
        }
        _ => return Ok(None),
    };
    Ok(Some((effect, value)))
}

pub(crate) fn bind<'a>(
    node: &'a Node,
    context: Context,
    compressors: impl IntoIterator<Item = &'a [u8]>,
) -> Binding<'a> {
    use NodeKind as Kind;
    if let Some(bound) = bind_shared(node)? {
        return Ok(Some(bound));
    }
    let kind = node.kind();
    let (raw, unsigned) = node.numeric_table_option().unwrap_or_default();
    let value = raw as i64;
    if matches!(
        kind,
        Kind::ProgressiveMergeNum | Kind::AutoIncrementCacheSize
    ) && !unsigned
    {
        return Err(Error::UnsignedRequired);
    }
    let (effect, value) = match kind {
        Kind::TableAutoIncrement => {
            if context.index {
                return Err(Error::Unsupported(
                    "specify autoincrement id in index option",
                ));
            }
            let text = node.table_auto_increment_seed().ok_or(Error::Unexpected)?;
            let digits = text.split(|byte| *byte == b'.').next().unwrap_or_default();
            if digits.is_empty() {
                return Err(Error::InvalidAutoIncrement);
            }
            (
                Effect::AutoIncrement(crate::storage_chunk::unsigned_digits(digits)),
                0,
            )
        }
        Kind::Engine => {
            let engine = node.table_option_engine().ok_or(Error::Unexpected)?;
            let name = engine.as_text();
            if !name.eq_ignore_ascii_case(b"InnoDB") && !name.eq_ignore_ascii_case(b"MyISAM") {
                return Err(Error::InvalidEngine(engine.span()));
            }
            (Effect::EngineWarning(name), 0)
        }
        Kind::Compression => {
            if context.index {
                return Err(Error::Unsupported(
                    "specify compress method in index option",
                ));
            }
            let name = trim_sql_space(node.table_option_string().ok_or(Error::Unexpected)?);
            let canonical =
                compressor_name(name, compressors).ok_or(Error::InvalidArgument(name))?;
            (Effect::Compression(canonical), 0)
        }
        Kind::StoreFormat => {
            if context.index {
                return Err(Error::Unsupported("specify store format in index option"));
            }
            let format = node.table_row_format().ok_or(Error::Unexpected)?;
            (Effect::RowFormat(format), 0)
        }
        Kind::TableMode => {
            let name = node.table_option_string().ok_or(Error::Unexpected)?;
            let mode = TableMode::from_name(name).ok_or(Error::UnsupportedTableMode(name))?;
            (Effect::TableMode(mode), 0)
        }
        Kind::SemistructEncodingType => {
            if context.index {
                return Err(Error::Unsupported(""));
            }
            let name = node.table_option_string().unwrap_or_default();
            let enabled = if name.is_empty() {
                false
            } else if name.eq_ignore_ascii_case(b"encoding") {
                true
            } else {
                return Err(Error::InvalidArgument(
                    b"semistruct encoding type, should be none or encoding",
                ));
            };
            (Effect::SemistructEncoding, i64::from(enabled))
        }
        Kind::ProgressiveMergeNum => {
            if context.index {
                return Err(Error::Unsupported(
                    "specify progressive merge num in index option",
                ));
            }
            if !(0..=100).contains(&value) {
                return Err(Error::InvalidArgument(b"progressive_merge_num"));
            }
            if context.create_table && !context.user_table {
                return Err(Error::NotAllowed);
            }
            if !context.create_table && !context.alter_table {
                return Err(Error::ParseSql);
            }
            (Effect::ProgressiveMerge, value)
        }
        Kind::MicroIndexClustered => {
            if context.index || !context.create_table {
                return Err(Error::Unsupported(
                    "micro_index_clustered outside CREATE TABLE",
                ));
            }
            (Effect::MicroIndex, value)
        }
        Kind::TabletSize => {
            if context.index {
                return Err(Error::Unexpected);
            }
            if value < 0 || value % (1 << 21) != 0 {
                return Err(Error::InvalidConfig);
            }
            (Effect::TabletSize, value)
        }
        Kind::PctFree => {
            let pctfree = raw as i32;
            if !(0..context.pctfree_limit).contains(&pctfree) {
                return Err(Error::InvalidConfig);
            }
            (Effect::PctFree, i64::from(pctfree))
        }
        Kind::AutoIncrementCacheSize => {
            if raw > 100_000_000 {
                return Err(Error::InvalidArgument(b"table auto_increment_cache_size"));
            }
            (Effect::AutoIncrementCache, value)
        }
        Kind::LobInrowThreshold => {
            if !context.has_session {
                return Err(Error::Unexpected);
            }
            if context.index {
                return Err(Error::Unsupported(""));
            }
            if !(0..=context.lob_threshold_max).contains(&value) {
                return Err(Error::InvalidArgument(
                    b"lob inrow threshold, should be [0, 786432]",
                ));
            }
            (Effect::LobThreshold, value)
        }
        Kind::ReadOnly | Kind::ReadWrite => (Effect::ReadOnly, i64::from(kind == Kind::ReadOnly)),
        Kind::Organization => {
            if context.alter_table {
                return Err(Error::Unsupported(
                    "organization in the alter table statement",
                ));
            }
            (Effect::Organization, 0)
        }
        _ => return Ok(None),
    };
    Ok(Some((effect, value)))
}
