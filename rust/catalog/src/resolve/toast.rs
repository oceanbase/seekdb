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

//! Expose external payloads through the auxiliary relation in the same
//! snapshot as the owner. A page holds four full-size chunk tuples.
use super::*;
use sql_types::postgres::acl::Privileges;
use std::ops::Bound::Unbounded;
use storage_row::ScanRange;
use values::ScalarValue;

const CHUNK: usize = 1996;

impl Resolver<'_, '_> {
    fn visit_toast(self, class: &Class, mut visit: impl FnMut(&[u8], u64, &[u8])) -> Result<()> {
        let owner = self
            .reader
            .all::<Class>()?
            .into_iter()
            .find(|row| row.reltoastrelid == class.oid)
            .ok_or(Error::InvalidCatalog)?;
        self.visit_heap(&owner, |codec, key, image| {
            codec
                .visit_external(image, |field, data| visit(key, field, data))
                .map_err(|_| Error::InvalidCatalog)
        })
    }

    fn visit_heap(
        self,
        owner: &Class,
        mut visit: impl FnMut(&row_store::RowCodec, &[u8], &[u8]) -> Result<()>,
    ) -> Result<()> {
        let schema = self.reader.column_schema(owner)?;
        let codec = row_store::RowCodec::new(schema).map_err(|_| Error::InvalidCatalog)?;
        let rows = self.reader.snapshot.scan(
            owner.root(self.reader.db)?,
            ScanRange {
                lower: Unbounded,
                upper: Unbounded,
                reverse: false,
                limit: usize::MAX,
            },
        )?;
        for row in rows {
            let (key, image) = row?;
            visit(&codec, &key, &image)?;
        }
        Ok(())
    }

    /// Size of the PostgreSQL main fork in the calling snapshot. Pack
    /// the stored widths into 8 KiB pages with line pointers and the
    /// relation's fillfactor. This counts the logical heap, not LSM
    /// compaction files shared by multiple row versions.
    pub fn relation_size(self, oid: Oid) -> Result<Option<u64>> {
        let Some(class) = self.reader.get::<Class>(oid)? else {
            return Ok(None);
        };
        if !matches!(class.relkind.as_str(), "r" | "m") || oid < Oid(crate::FIRST) {
            return self.table_size(oid);
        }
        const BLOCK: usize = 8192;
        const PAGE_HEADER: usize = 24;
        const ITEM: usize = 4;
        const MAX_TUPLE: usize = BLOCK - PAGE_HEADER - ITEM;
        const NEAR_EMPTY: usize = MAX_TUPLE - ((BLOCK - PAGE_HEADER) / (24 + ITEM) / 8) * ITEM;
        let factor = class
            .reloptions
            .as_deref()
            .and_then(|options| {
                options
                    .trim_matches(['{', '}'])
                    .split(',')
                    .find_map(|s| s.strip_prefix("fillfactor="))
            })
            .map(str::parse::<usize>)
            .transpose()
            .map_err(|_| Error::InvalidCatalog)?
            .unwrap_or(100);
        let reserve = BLOCK * (100 - factor.min(100)) / 100;
        let mut pages = 0u64;
        let mut free = 0usize;
        self.visit_heap(&class, |codec, _, image| {
            let size = codec
                .heap_tuple_bytes(image)
                .map_err(|_| Error::InvalidCatalog)?;
            // Retain room for updates except on nearly empty pages or
            // when a large tuple could not otherwise fit on any page.
            let needed = (size + reserve).min(NEAR_EMPTY).max(size);
            if free < needed + ITEM {
                let added = (size + ITEM).div_ceil(BLOCK - PAGE_HEADER);
                pages += added as u64;
                free = (BLOCK - PAGE_HEADER) * added;
            }
            free -= size + ITEM;
            Ok(())
        })?;
        Ok(Some(pages * BLOCK as u64))
    }

    pub(super) fn toast_size(self, class: &Class) -> Result<Option<u64>> {
        let mut pages = 0;
        let mut free = 0;
        self.visit_toast(class, |_, _, payload| {
            for chunk in payload.chunks(CHUNK) {
                // Item pointer plus aligned heap tuple header, OID, ordinal and varlena.
                let bytes = 4 + (36 + chunk.len()).next_multiple_of(8);
                if bytes > free {
                    pages += 1;
                    free = 8192 - 24;
                }
                free -= bytes;
            }
        })?;
        Ok(Some(pages * 8192))
    }

    pub fn toast_rows(self, oid: Oid, role: Oid) -> Result<Vec<Vec<ScalarValue>>> {
        use std::hash::{Hash, Hasher};
        let class = self.reader.require::<Class>(oid)?;
        if class.relkind != "t" {
            return Err(Error::WrongObjectType);
        }
        if !self
            .reader
            .relation_rights(&class, role)?
            .contains(Privileges::SELECT)
        {
            return Err(Error::RelationPermission("table", class.relname));
        }
        let mut rows = Vec::new();
        let mut ids = std::collections::BTreeSet::new();
        self.visit_toast(&class, |key, field, payload| {
            // The physical locator is wider than a PostgreSQL OID. Map the
            // owner key and field into the auxiliary table's OID space.
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            (key, field).hash(&mut hash);
            let mut id = hash.finish() as u32;
            while id == 0 || !ids.insert(id) {
                id = id.wrapping_add(1);
            }
            for (seq, chunk) in payload.chunks(CHUNK).enumerate() {
                rows.push(vec![
                    ScalarValue::bigint(i64::from(id)),
                    ScalarValue::integer(seq as i32),
                    ScalarValue::binary(chunk.into()),
                ]);
            }
        })?;
        Ok(rows)
    }
}
