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
use crate::sstable::{macro_block, row_end};

struct ChangeSpan<'a> {
    table: &'a Sstable,
    first: Vec<u8>,
    last: Vec<u8>,
    streak: usize,
}

impl ChangeSpan<'_> {
    fn overlaps(&self, after: Option<&[u8]>, end: &[u8]) -> bool {
        self.first.as_slice() <= end && after.is_none_or(|a| self.last.as_slice() > a)
    }

    // Only a span straddling both fences can hide a gap. Keep pending
    // identities on the normal version merge path.
    fn may_touch_macro(&mut self, after: Option<&[u8]>, end: &[u8]) -> Result<bool> {
        let Some(after) = after else { return Ok(self.first.as_slice() <= end) };
        if self.first.as_slice() > after || end >= self.last.as_slice() || self.table.has_pending() {
            return Ok(self.overlaps(Some(after), end));
        }

        // Probe logarithmically across dense updates. Skipping a probe can
        // only forgo reuse, never certify a block as clean.
        self.streak += 1;
        if !self.streak.is_power_of_two() {
            return Ok(true);
        }
        // Seek past every version of the previous fence. The first physical
        // key (including a tombstone) bounds the gap for later blocks too.
        let lo = row_end(self.table.tablet, after);
        let hi = self.table.macros.last().to_vec();
        let next = self.table
            .first_row((Bound::Included(lo), Bound::Included(hi)), Projection::Keys)?
            .ok_or(InvalidData)?;
        if next.key.as_slice() <= end {
            return Ok(true);
        }
        self.first = next.key;
        self.streak = 0;
        Ok(false)
    }
}

fn overlaps_macro(changes: &mut [ChangeSpan<'_>], after: Option<&[u8]>, end: &[u8]) -> Result<bool> {
    for change in changes {
        if change.may_touch_macro(after, end)? {
            return Ok(true);
        }
    }
    Ok(false)
}

impl Sstable {
    pub fn is_single_version(&self) -> bool {
        self.single_through != u64::MAX && !self.has_pending()
    }
    fn key_span(&self) -> Result<ChangeSpan<'_>> {
        let first = self.read_macroblock(0)?;
        let block = first.open()?;
        let mut scratch = Vec::new();
        let micro = block.projected(0, &mut scratch, Some(&[0]))?;
        Ok(ChangeSpan {
            table: self,
            streak: 0,
            first: logical(micro.cell(0, 0)?.bytes()?)?,
            last: logical(self.macros.last())?,
        })
    }
}

impl RowWriter<'_> {
    fn boundary(&mut self) -> Result<()> {
        self.seal_microblock()?;
        self.table
            .seal_macroblock(macro_block::Writer::new(self.table.normal_limit)?)
    }

    fn copy_child(&mut self, end: &[u8], bytes: &[u8], filter: &[u8]) -> Result<()> {
        self.seal_microblock()?;
        if !self.table.pending.append_encoded(end, bytes, filter)? {
            self.boundary()?;
            if !self.table.pending.append_encoded(end, bytes, filter)? {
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
        let mut changes = tables
            .filter(|t| !std::ptr::eq(*t, base))
            .map(|t| t.key_span())
            .collect::<Result<Vec<_>>>()?;
        self.table.has_resolved |= base.has_resolved;
        let mut cursor: Option<Vec<u8>> = None;
        let mut gap = None;
        // Coalesce adjacent dirty children so each overlap is streamed once.
        let mut visit = |writer: &mut Self,
                         cursor: Option<Vec<u8>>,
                         dirty: bool,
                         child: Option<(&[u8], &[u8], &[u8])>,
                         fence: &[u8],
                         source: &crate::sstable::index::Entry<'_>|
         -> std::result::Result<(), E> {
            if dirty {
                if gap.is_none() {
                    gap = Some(cursor);
                }
            } else {
                if let Some(start) = gap.take() {
                    merge(writer, lower(&start), Bound::Included(cursor.as_deref().unwrap()))?;
                }
                // A reused block bypasses append_version and its logical fences.
                writer.spans = None;
                writer.table.single_through = writer.table.single_through.max(source.single_through);
                if let Some((key, bytes, filter)) = child {
                    writer.copy_child(key, bytes, filter)?;
                    writer.table.pending_through = writer.table.pending_through.max(source.single_through);
                } else {
                    writer.boundary()?;
                    writer.table.link_macro(fence.to_vec(), source.object.clone(), source.single_through)?;
                    writer.last_key = Some(fence.to_vec());
                }
            }
            Ok(())
        };
        let mut pin = None;
        for i in 0..base.macroblock_count() {
            let (fence, source) = base.macros.entry(i, &mut pin)?;
            let end = logical(fence)?;
            let single_version = source.single_through <= through;
            let dirty = !single_version || overlaps_macro(&mut changes, cursor.as_deref(), &end)?;
            if !single_version || !dirty
                || source.object.reference().length.get() > self.table.normal_limit as u64
            {
                visit(self, cursor, dirty, None, fence, &source)?;
                cursor = Some(end);
                continue;
            }
            let data = base.read_entry(&source)?;
            let block = data.open()?;
            for n in 0..block.microblock_count() {
                let key = block.child_end(n).map_err(crate::sstable::Error::from)?;
                let (a, b) = block.child_range(n).map_err(crate::sstable::Error::from)?;
                let end = logical(key)?;
                let dirty = changes.iter().any(|c| c.overlaps(cursor.as_deref(), &end));
                let filter = block.child_filter(n).map_err(crate::sstable::Error::from)?;
                visit(self, cursor, dirty, Some((key, &data.0[a..b], filter)), fence, &source)?;
                cursor = Some(end);
            }
        }
        if let Some(start) = gap {
            merge(self, lower(&start), Bound::Unbounded)?;
        } else if changes.iter().any(|c| Some(&c.last) > cursor.as_ref()) {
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
