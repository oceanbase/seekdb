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

//! Interruptible access to borrowed objects and arrays, including the
//! PostgreSQL binary offsets used as JSONPath object identities.
use super::*;
use pg::container::{self, ContainerCursor, Entry};

struct ScanError(Error);

impl From<pg::Error> for ScanError {
    fn from(_: pg::Error) -> Self {
        Self(Error::InvalidText)
    }
}

impl Context<'_> {
    fn tick(&self, work: usize) -> std::result::Result<(), ScanError> {
        // Small values share the normal instruction counter. A long token
        // must yield even if the container has only one element.
        if work > 1 {
            self.control.check()
        } else {
            self.poll()
        }
        .map_err(ScanError)
    }

    pub(super) fn character(
        &self,
        chars: &mut container::StringCursor<'_>,
    ) -> Result<Option<char>> {
        chars.read(&mut |work| self.tick(work)).map_err(|e| e.0)
    }

    fn header(&self, raw: &str) -> Result<usize> {
        container::container_header(raw, &mut |work| self.tick(work)).map_err(|e| e.0)
    }

    pub(super) fn array_len(&self, raw: &str) -> Result<usize> {
        Ok((self.header(raw)? - 4) / 4)
    }

    fn read(&self, cursor: &mut ContainerCursor, raw: &str) -> Result<Option<Entry>> {
        cursor
            .read(raw, &mut |work| self.tick(work))
            .map_err(|e| e.0)
    }
}

/// Binary offsets are needed only for keyvalue(). Rewinding the input
/// resets the JEntry offset as well as the text position.
pub(super) struct Children<'d> {
    pub(super) parent: Item<'d>,
    cursor: ContainerCursor,
    header: usize,
    offset: usize,
}

impl<'d> Children<'d> {
    pub(super) fn new(cx: &Context<'_>, parent: Item<'d>) -> Result<Self> {
        let header = if cx.with_ids && parent.starts_with(['[', '{']) {
            cx.header(&parent)?
        } else {
            0
        };
        Ok(Self {
            parent,
            cursor: ContainerCursor::default(),
            header,
            offset: header,
        })
    }

    pub(super) fn rewind(&mut self) {
        self.cursor = ContainerCursor::default();
        self.offset = self.header;
    }

    pub(super) fn known_array_len(&self) -> Option<usize> {
        self.header.checked_sub(4).map(|bytes| bytes / 4)
    }

    pub(super) fn done(&self) -> bool {
        self.cursor.done(&self.parent)
    }

    pub(super) fn next(
        &mut self,
        cx: &Context<'_>,
    ) -> Result<Option<(Option<std::ops::Range<usize>>, Item<'d>)>> {
        let Some(entry) = cx.read(&mut self.cursor, &self.parent)? else {
            return Ok(None);
        };
        let mut id = 0;
        if self.header != 0 {
            id = self.parent.id + self.offset.next_multiple_of(4) as u64;
            if !self.done() {
                self.offset = container::end_offset(
                    &self.parent[entry.value.clone()],
                    self.offset,
                    &mut |work| cx.tick(work),
                )
                .map_err(|e| e.0)?;
            }
        }
        Ok(Some((entry.key, self.parent.child(entry.value, id))))
    }
}

impl<'d> Context<'d> {
    pub(super) fn field(&self, value: &Item<'d>, name: &str) -> Result<Option<Item<'d>>> {
        let mut fields = Children::new(self, value.clone())?;
        while let Some((key, item)) = fields.next(self)? {
            let raw = &value[key.ok_or(Error::InvalidText)?];
            let mut key = container::StringCursor::new(raw).map_err(|_| Error::InvalidText)?;
            let mut expected = name.chars();
            loop {
                let ch = self.character(&mut key)?;
                if ch != expected.next() {
                    break;
                }
                if ch.is_none() {
                    return Ok(Some(item));
                }
            }
        }
        Ok(None)
    }

    // PG19 executeKeyValueMethod assigns a new base before executing
    // descendants. The next sibling must wait for those descendants.
    pub(super) fn key_value(
        &self,
        parent: &Item<'d>,
        cursor: &mut ContainerCursor,
    ) -> Result<Option<Item<'d>>> {
        let Some(entry) = self.read(cursor, parent)? else {
            return Ok(None);
        };
        let key = &parent[entry.key.ok_or(Error::InvalidText)?];
        let mut item = self.join(&[
            r#"{"id": "#,
            &parent.id.to_string(),
            r#", "key": "#,
            key,
            r#", "value": "#,
            &parent[entry.value],
            "}",
        ])?;
        item.id = self.generated.get() * OBJECT_ID_STRIDE;
        self.generated.set(self.generated.get() + 1);
        Ok(Some(item))
    }
}
