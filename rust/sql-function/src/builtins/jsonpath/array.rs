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

//! Scan one element at a time. Only last, strict slice bounds and keyvalue()
//! offsets need the cardinality before results can be emitted.
use super::*;

pub(super) fn read<T: AsRef<str>>(cursor: &mut pg::ArrayCursor<T>) -> Result<Option<(&str, u64)>> {
    cursor.read().map_err(|_| Error::InvalidText)
}

impl Context<'_> {
    pub(super) fn array_len(&self, raw: &str) -> Result<usize> {
        let mut cursor = pg::ArrayCursor::new(raw).map_err(|_| Error::InvalidText)?;
        let mut n = 0;
        while read(&mut cursor)?.is_some() {
            self.poll()?;
            n += 1;
        }
        Ok(n)
    }

    pub(super) fn cursor<T: AsRef<str>>(&self, raw: T, id: u64) -> Result<pg::ArrayCursor<T>> {
        let count = self
            .with_ids
            .then(|| self.array_len(raw.as_ref()))
            .transpose()?;
        let cursor = pg::ArrayCursor::new(raw).map_err(|_| Error::InvalidText)?;
        Ok(match count {
            Some(n) => cursor.with_offsets(id, n),
            None => cursor,
        })
    }

    pub(super) fn array_item(&self, raw: &str, id: u64, retained: usize) -> Result<Item> {
        self.check_budget(
            retained
                .saturating_add(std::mem::size_of::<Item>())
                .saturating_add(raw.len()),
        )?;
        Ok(Item {
            raw: raw.to_owned(),
            datetime: None,
            id,
        })
    }

    pub(super) fn elements(&self, value: &Item, dest: &mut Items) -> Result<()> {
        let mut cursor = self.cursor(value.raw.as_str(), value.id)?;
        while !self.complete(dest) {
            let Some((raw, id)) = read(&mut cursor)? else {
                break;
            };
            self.poll()?;
            if !dest.full() {
                self.push(dest, self.array_item(raw, id, dest.bytes)?)?;
            }
        }
        Ok(())
    }

    pub(super) fn subscripts(
        &self,
        value: &Item,
        ranges: &[(Expr, Option<Expr>)],
        scope: Scope<'_>,
        dest: &mut Items,
    ) -> Result<()> {
        let invalid = || {
            report(
                SqlState::INVALID_SQL_JSON_SUBSCRIPT,
                "jsonpath array subscript is out of bounds",
            )
        };
        let scalar = !value.starts_with('[');
        let last = if scalar {
            Some(0)
        } else if ranges
            .iter()
            .all(|(start, end)| matches!(start, Expr::Number(_)) && end.is_none())
        {
            None
        } else {
            Some(self.array_len(value)? as i64 - 1)
        };
        let scope = Scope { last, ..scope };
        let mut cursor = None;
        let mut position = 0;
        for (a, b) in ranges {
            if self.complete(dest) {
                break;
            }
            let lo = self.index(a, scope)?;
            let hi = match b {
                Some(b) => self.index(b, scope)?,
                None => lo,
            };
            if !self.lax && (lo < 0 || lo > hi || last.is_some_and(|n| hi > n)) {
                return Err(invalid());
            }
            let lo = lo.max(0);
            let hi = hi.min(last.unwrap_or(i64::MAX));
            if hi < lo {
                continue;
            }
            if scalar {
                self.push(dest, value.clone())?;
                continue;
            }
            // Adjacent slices share a cursor. A repeated or earlier subscript
            // must see the original value again, in the caller's order.
            if position > lo || cursor.is_none() {
                cursor = Some(self.cursor(value.raw.as_str(), value.id)?);
                position = 0;
            }
            let source = cursor.as_mut().ok_or(Error::InvalidProgram)?;
            while position <= hi && !self.complete(dest) {
                self.poll()?;
                let Some((raw, id)) = read(source)? else {
                    if self.lax {
                        break;
                    }
                    return Err(invalid());
                };
                if position >= lo && !dest.full() {
                    self.push(dest, self.array_item(raw, id, dest.bytes)?)?;
                }
                position += 1;
            }
        }
        Ok(())
    }
}
