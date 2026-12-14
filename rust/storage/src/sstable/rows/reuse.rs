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

//! Only a disjoint single-version block can bypass the caller's MVCC merge.
//! Logical (unescaped) key boundaries keep every version of a key together.
use super::*;
use crate::sstable::macro_block;

impl Sstable {
    pub fn single_version_at(&self, through: u64) -> bool {
        self.single_through != u64::MAX && self.single_through <= through && !self.has_pending()
    }
    fn key_span(&self) -> Result<(Vec<u8>, Vec<u8>)> {
        let first = self.read_macroblock(0)?;
        let block = first.open()?;
        let mut scratch = Vec::new();
        let micro = block.projected(0, &mut scratch, Some(&[0]))?;
        Ok((
            decode_key(micro.cell(0, 0)?.bytes()?)?.0,
            decode_key(self.macros.last())?.0,
        ))
    }
}

impl RowWriter<'_> {
    fn boundary(&mut self) -> Result<()> {
        self.seal_microblock()?;
        self.table
            .seal_macroblock(macro_block::Writer::new(self.table.normal_limit)?)
    }

    fn copy_child(&mut self, end: &[u8], bytes: &[u8]) -> Result<()> {
        self.seal_microblock()?;
        if !self.table.pending.append_encoded(end, bytes)? {
            self.boundary()?;
            if !self.table.pending.append_encoded(end, bytes)? {
                return Err(InvalidData.into());
            }
        }
        self.last_key = Some(end.to_vec());
        Ok(())
    }

    /// Delegate all overlapping key intervals to the same version filter used
    /// by a full merge. A borrowed macro keeps its original object hold.
    pub fn merge_ranges<E: From<crate::sstable::Error>>(
        &mut self,
        tables: &[impl AsRef<Sstable>],
        through: u64,
        mut merge: impl FnMut(&mut Self, Bound<&[u8]>, Bound<&[u8]>) -> std::result::Result<(), E>,
    ) -> std::result::Result<(), E> {
        let through = through.min(u64::MAX - 1);
        let tables = tables.iter().map(AsRef::as_ref);
        let base = tables
            .clone()
            .filter(|t| {
                t.overflow.is_empty()
                    && t.layout == self.table.layout
                    && t.tablet == self.table.tablet
                    && t.belongs_to(self.table.file)
                    && t.inline.is_none()
            })
            .max_by_key(|t| t.macros.len());
        let Some(base) = base else {
            return merge(self, Bound::Unbounded, Bound::Unbounded);
        };
        let changes = tables
            .filter(|t| !std::ptr::eq(*t, base))
            .map(|t| t.key_span())
            .collect::<Result<Vec<_>>>()?;
        let overlaps = |after: Option<&[u8]>, end: &[u8]| {
            changes
                .iter()
                .any(|(lo, hi)| lo.as_slice() <= end && after.is_none_or(|a| hi.as_slice() > a))
        };
        self.table.has_resolved |= base.has_resolved;
        let mut cursor: Option<Vec<u8>> = None;
        let mut gap = None;
        // Coalesce adjacent dirty children so each overlap is streamed once.
        let mut visit = |writer: &mut Self,
                         end: &[u8],
                         child: Option<(&[u8], &[u8])>,
                         fence: &[u8],
                         source: &crate::sstable::index::Entry<'_>|
         -> std::result::Result<(), E> {
            if source.single_through > through || overlaps(cursor.as_deref(), end) {
                if gap.is_none() {
                    gap = Some(cursor.take());
                }
            } else {
                if let Some(start) = gap.take() {
                    merge(writer, lower(&start), Bound::Included(cursor.as_deref().unwrap()))?;
                }
                writer.table.single_through = writer.table.single_through.max(source.single_through);
                if let Some((key, bytes)) = child {
                    writer.copy_child(key, bytes)?;
                    writer.table.pending_through = writer.table.pending_through.max(source.single_through);
                } else {
                    writer.boundary()?;
                    writer.table.link_macro(fence.to_vec(), source.object.clone(), source.single_through)?;
                    writer.last_key = Some(fence.to_vec());
                }
            }
            cursor = Some(end.to_vec());
            Ok(())
        };
        let mut prior = None;
        let mut pin = None;
        for i in 0..base.macroblock_count() {
            let (fence, source) = base.macros.entry(i, &mut pin)?;
            let end = logical(fence)?;
            if source.single_through > through
                || !overlaps(prior.as_deref(), &end)
                || source.object.reference().length.get() > self.table.normal_limit as u64
            {
                visit(self, &end, None, fence, &source)?;
                prior = Some(end);
                continue;
            }
            let data = base.read_entry(&source)?;
            let block = data.open()?;
            for n in 0..block.microblock_count() {
                let key = block.child_end(n).map_err(crate::sstable::Error::from)?;
                let (a, b) = block.child_range(n).map_err(crate::sstable::Error::from)?;
                visit(self, &logical(key)?, Some((key, &data.0[a..b])), fence, &source)?;
            }
            prior = Some(end);
        }
        if let Some(start) = gap {
            merge(self, lower(&start), Bound::Unbounded)?;
        } else if changes.iter().any(|(_, hi)| Some(hi) > cursor.as_ref()) {
            merge(self, lower(&cursor), Bound::Unbounded)?;
        }
        Ok(())
    }
}
fn lower(key: &Option<Vec<u8>>) -> Bound<&[u8]> {
    key.as_deref().map_or(Bound::Unbounded, Bound::Excluded)
}
fn logical(key: &[u8]) -> Result<Vec<u8>> {
    Ok(decode_key(key)?.0)
}
