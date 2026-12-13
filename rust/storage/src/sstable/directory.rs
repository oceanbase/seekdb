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

//! Optional cache of a macroblock's independently checked on-disk directory.
use crate::sstable::{index::Entry, macro_block, Result};
use crate::io::{IndexCharge, VerifiedSpan};

pub(super) const INDEX_BUDGET: usize = 4 << 20;

struct Child {
    key: std::ops::Range<u32>,
    span: VerifiedSpan,
}

#[derive(Default)]
struct Entries {
    keys: Vec<u8>,
    children: Vec<Child>,
}

pub(super) struct Directory {
    entries: Entries,
    _charge: IndexCharge,
}

impl Entries {
    fn key(&self, child: &Child) -> &[u8] {
        &self.keys[child.key.start as usize..child.key.end as usize]
    }

    fn read(&self, item: &Entry<'_>, lo: &[u8], hi: &[u8]) -> Result<Option<Vec<u8>>> {
        let i = self.children.partition_point(|child| self.key(child) < lo);
        let Some(child) = self.children.get(i) else {
            return Ok(None);
        };
        // Equality can continue into the next child for a repeated physical key.
        if hi >= self.key(child) {
            return Ok(None);
        }
        Ok(Some(item.object.read_span(&child.span)?))
    }
}

pub(super) fn read(item: &Entry<'_>, lo: &[u8], hi: &[u8]) -> Result<Option<Vec<u8>>> {
    if let Some(dir) = item.directory.get() {
        return dir.entries.read(item, lo, hi);
    }
    let Some(suffix) = item.object.read_suffix()? else {
        return Ok(None);
    };
    let mut entries = Entries::default();
    macro_block::directory(
        &suffix,
        item.object.reference().length.get() as usize,
        |key, span| {
            let start = entries.keys.len() as u32;
            entries.keys.extend_from_slice(key);
            entries.children.push(Child {
                key: start..entries.keys.len() as u32,
                span,
            });
        },
    )?;
    entries.children.shrink_to_fit();
    entries.keys.shrink_to_fit();
    let bytes =
        size_of::<Directory>() + entries.keys.capacity() + entries.children.capacity() * size_of::<Child>();
    // A failed reservation cannot make subsequent probes read the whole macroblock.
    let result = entries.read(item, lo, hi)?;
    if let Some(charge) = item.object.charge_index(bytes, INDEX_BUDGET) {
        let _ = item.directory.set(Box::new(Directory {
            entries,
            _charge: charge,
        }));
    }
    Ok(result)
}
