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

use config::config;
use sql_parser::TableOrganization;

use crate::scalar_table_option::compressor_name;

#[derive(Clone, Copy)]
pub(crate) struct KeyLayout {
    pub(crate) heap: bool,
    pub(crate) has_physical_primary: bool,
}

impl KeyLayout {
    pub(crate) fn for_create(organization: TableOrganization, has_physical_primary: bool) -> Self {
        Self {
            heap: organization == TableOrganization::Heap,
            has_physical_primary,
        }
    }

    pub(crate) fn needs_tablet_sequence(self) -> bool {
        self.heap || !self.has_physical_primary
    }
}

pub(crate) struct Facts {
    pub(crate) tablet_size: Option<i64>,
    pub(crate) progressive_merge_num: Option<i64>,
    pub(crate) explicit_format: bool,
    pub(crate) explicit_compressor: bool,
    pub(crate) max_compressor_buffer: usize,
    pub(crate) lob_threshold: Option<i64>,
    pub(crate) session_lob_threshold: i64,
    pub(crate) lob_bounds: std::ops::RangeInclusive<i64>,
    pub(crate) auto_increment_cache: Option<i64>,
    pub(crate) semistruct_encoding: bool,
}

pub(crate) enum Compression<'a> {
    Explicit,
    Configured(&'a [u8]),
    NameTooLong,
    Unknown,
}

pub(crate) struct Storage<'a> {
    pub(crate) tablet_size: i64,
    pub(crate) progressive_merge_num: i64,
    pub(crate) default_format: Option<String>,
    pub(crate) compression: Compression<'a>,
    pub(crate) lob_threshold: Result<i64, i64>,
    pub(crate) auto_increment_cache: Option<i64>,
    pub(crate) semistruct_supported: bool,
}

impl<'a> Storage<'a> {
    pub(crate) fn resolve(facts: Facts, compressors: impl Iterator<Item = &'a [u8]>) -> Self {
        let tablet_size = facts.tablet_size.unwrap_or_else(config::tablet_size);
        let progressive_merge_num = facts
            .progressive_merge_num
            .unwrap_or_else(config::default_progressive_merge_num);
        let default_format = (!facts.explicit_format).then(config::default_row_format);
        let compression = if facts.explicit_compressor {
            Compression::Explicit
        } else {
            let configured = config::default_compress_func();
            configured_compression(
                configured.as_bytes(),
                facts.max_compressor_buffer,
                compressors,
            )
        };
        let lob_threshold = match facts.lob_threshold {
            Some(value) => Ok(value),
            None if facts.lob_bounds.contains(&facts.session_lob_threshold) => {
                Ok(facts.session_lob_threshold)
            }
            None => Err(facts.session_lob_threshold),
        };
        Self {
            tablet_size,
            progressive_merge_num,
            default_format,
            compression,
            lob_threshold,
            auto_increment_cache: facts.auto_increment_cache,
            semistruct_supported: !facts.semistruct_encoding,
        }
    }
}

fn configured_compression<'a>(
    name: &[u8],
    buffer_size: usize,
    compressors: impl Iterator<Item = &'a [u8]>,
) -> Compression<'a> {
    if name.len() >= buffer_size {
        return Compression::NameTooLong;
    }
    let name = name.split(|byte| *byte == 0).next().unwrap_or_default();
    compressor_name(name, compressors).map_or(Compression::Unknown, Compression::Configured)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_compression_keeps_buffer_and_c_string_rules() {
        let codecs = [b"none".as_slice(), b"zstd".as_slice()];
        assert!(matches!(
            configured_compression(b"NoNe\0suffix", 32, codecs.into_iter()),
            Compression::Configured(b"none")
        ));
        assert!(matches!(
            configured_compression(b"none", 4, codecs.into_iter()),
            Compression::NameTooLong
        ));
        assert!(matches!(
            configured_compression(b"unknown", 32, codecs.into_iter()),
            Compression::Unknown
        ));
    }
}
