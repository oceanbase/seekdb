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
pub(crate) enum Effect {
    SemistructEncoding,
    ProgressiveMerge,
    MicroIndex,
    Parallel,
    BlockSize,
    TabletSize,
    PctFree,
    AutoIncrementCache,
    LobThreshold,
    ReadOnly,
    Organization,
}

pub(crate) enum Error {
    UnsignedRequired,
    InvalidArgument(&'static str),
    Unsupported(&'static str),
    BlockSize,
    InvalidConfig,
    NotAllowed,
    ParseSql,
    Unexpected,
}

pub(crate) fn bind(node: &Node, context: Context) -> Result<Option<(Effect, i64)>, Error> {
    use NodeKind as Kind;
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
        Kind::SemistructEncodingType => {
            if context.index {
                return Err(Error::Unsupported(""));
            }
            let name = node.semistruct_encoding_name().unwrap_or_default();
            let enabled = if name.is_empty() {
                false
            } else if name.eq_ignore_ascii_case(b"encoding") {
                true
            } else {
                return Err(Error::InvalidArgument(
                    "semistruct encoding type, should be none or encoding",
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
                return Err(Error::InvalidArgument("progressive_merge_num"));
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
        Kind::Parallel => {
            if value <= 0 {
                return Err(Error::InvalidArgument("positive parallel degree"));
            }
            (Effect::Parallel, value)
        }
        Kind::BlockSize => {
            if !(1024..=1_048_576).contains(&value) {
                return Err(Error::BlockSize);
            }
            (Effect::BlockSize, value)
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
                return Err(Error::InvalidArgument("table auto_increment_cache_size"));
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
                    "lob inrow threshold, should be [0, 786432]",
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
