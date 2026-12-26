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
use crate::io::{IndexCharge, SpanReader, VerifiedSpan};
use crate::sstable::{index::Entry, macro_block, Result};

pub(super) const INDEX_BUDGET: usize = 4 << 20;

struct Child {
    key: std::ops::Range<u32>,
    span: VerifiedSpan,
    filter: std::ops::Range<u32>,
}

#[derive(Default)]
struct Entries {
    keys: Vec<u8>,
    children: Vec<Child>,
}

pub(super) struct Directory {
    entries: Entries,
    pub(super) reader: SpanReader,
    _charge: IndexCharge,
}

impl Entries {
    fn key(&self, child: &Child) -> &[u8] {
        &self.keys[child.key.start as usize..child.key.end as usize]
    }

    fn visit(
        &self,
        reader: &SpanReader,
        lo: &[u8],
        probe: Probe<'_>,
        mut visit: impl FnMut(&[u8], usize, usize) -> Result<()>,
    ) -> Result<bool> {
        let first = self.children.partition_point(|child| self.key(child) < lo);
        if first == self.children.len() {
            return Ok(true);
        }
        let end = match probe {
            Probe::First(point) => {
                let filter = &self.children[first].filter;
                if point.is_some_and(|row| {
                    !super::bloom::may_contain(
                        &self.keys[filter.start as usize..filter.end as usize],
                        row,
                    )
                }) {
                    return Ok(true);
                }
                if point.is_some() {
                    visit_point(reader, &self.children[first].span, |data| visit(data, 0, 1))?;
                    return Ok(true);
                }
                first + 1
            }
            // Include the following child when a repeated physical key spans a fence.
            Probe::Through(hi) => {
                let last = self.children.partition_point(|child| self.key(child) <= hi);
                (last + 1).min(self.children.len())
            }
        };
        if first == 0 && end == self.children.len() {
            return Ok(false);
        }
        let spans = self.children[first..end].iter().map(|child| &child.span);
        let mut offset = 0;
        reader.visit_spans(spans, |data| {
            let result = visit(data, offset, end - first);
            offset += 1;
            result
        })?;
        Ok(true)
    }
}

// Scans retain their coalesced reads and cannot displace a point working set.
fn visit_point(
    reader: &SpanReader,
    span: &VerifiedSpan,
    mut visit: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    use crate::io::span_cache::Lookup;

    let id = reader.object.reference().first;
    let cache = reader.cache();
    let spans = std::iter::once(span);
    match cache.lookup(id, span) {
        Lookup::Hit(bytes) => visit(&bytes),
        Lookup::Bypass => reader.visit_spans(spans, visit),
        Lookup::Admit => reader.visit_spans(spans, |data| {
            let mut scratch = Vec::new();
            let plain = super::codec::expand(data, &mut scratch, &mut Default::default())?;
            visit(plain)?;
            cache.insert(id, span, plain);
            Ok(())
        }),
    }
}

pub(super) enum Probe<'a> {
    First(Option<&'a [u8]>),
    Through(&'a [u8]),
}

/// Visit each contiguous child with its zero-based offset and the number selected.
/// False requests the regular whole-block path. No child has been visited in that case.
pub(super) fn visit(
    item: &Entry<'_>,
    lo: &[u8],
    probe: Probe<'_>,
    visit: impl FnMut(&[u8], usize, usize) -> Result<()>,
) -> Result<bool> {
    if let Some(dir) = item.directory.get() {
        return dir.entries.visit(&dir.reader, lo, probe, visit);
    }
    let Some(reader) = item.object.span_reader()? else {
        return Ok(false);
    };
    let Some(suffix) = reader.read_suffix()? else {
        return Ok(false);
    };
    let mut entries = Entries::default();
    macro_block::directory(
        &suffix,
        item.object.reference().length.get() as usize,
        |key, span, filter| {
            let start = entries.keys.len() as u32;
            entries.keys.extend_from_slice(key);
            let end = entries.keys.len() as u32;
            entries.keys.extend_from_slice(filter);
            entries.children.push(Child {
                key: start..end,
                filter: end..entries.keys.len() as u32,
                span,
            });
        },
    )?;
    entries.children.shrink_to_fit();
    entries.keys.shrink_to_fit();
    let bytes = size_of::<Directory>()
        + entries.keys.capacity()
        + entries.children.capacity() * size_of::<Child>();
    // A failed reservation cannot make subsequent probes read the whole macroblock.
    let result = entries.visit(&reader, lo, probe, visit)?;
    if let Some(charge) = reader.cache_charge(bytes, INDEX_BUDGET) {
        let _ = item.directory.set(Box::new(Directory {
            entries,
            reader,
            _charge: charge,
        }));
    }
    Ok(result)
}
