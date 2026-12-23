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

use super::*;

impl CatalogEdit<'_> {
    pub fn create_large_object(&self, requested: Oid) -> Result<Oid, Error> {
        let writer = self.writer();
        let mut oid = requested;
        if oid == Oid::INVALID {
            loop {
                oid = writer.oid()?;
                if writer.read.get::<LargeObjectMetadata>(oid)?.is_none() {
                    break;
                }
            }
        } else if writer.read.get::<LargeObjectMetadata>(oid)?.is_some() {
            return Err(Error::DuplicateLargeObject);
        }
        writer.pin_owner(self.actor)?;
        let row = LargeObjectMetadata {
            oid,
            lomowner: self.actor,
            lomacl: None,
            _dependency: i64::from(writer.oid()?),
        };
        writer.insert_with_defaults(&row, Oid::INVALID)?;
        Ok(oid)
    }

    pub fn unlink_large_object(&self, oid: Oid, compat: bool) -> Result<(), Error> {
        let writer = self.writer();
        let row = writer
            .read
            .get::<LargeObjectMetadata>(oid)?
            .ok_or(Error::MissingLargeObject(oid.0))?;
        if !compat
            && !writer
                .read
                .role_privilege(self.actor, row.lomowner, "USAGE")?
        {
            return Err(Error::NotOwner("large object", oid.0.to_string()));
        }
        writer.lock_catalog_row(LargeObjectMetadata::DEF.tablet(writer.read.db), oid)?;
        writer.remove_object(row.acl_address())
    }
}

// PostgreSQL stores sparse 2 KiB pages. The last page determines EOF.
const PAGE: i64 = 2048;
const MAX_SIZE: i64 = i32::MAX as i64 * PAGE;

impl LargeObject {
    fn page(loid: Oid, pageno: i64) -> Self {
        Self {
            _key: (i64::from(loid) << 32) | pageno,
            loid,
            pageno,
            data: Vec::new(),
        }
    }
}

impl CatalogEdit<'_> {
    pub fn check_large_object(&self, oid: Oid, write: bool, compat: bool) -> Result<(), Error> {
        use sql_types::postgres::acl::Privileges;
        let read = self.writer().read;
        let row = read
            .get::<LargeObjectMetadata>(oid)?
            .ok_or(Error::MissingLargeObject(oid.0))?;
        if !compat
            && (!read.has_acl(&row, self.actor, Privileges::SELECT, Privileges::default())?
                || (write
                    && !read.has_acl(
                        &row,
                        self.actor,
                        Privileges::UPDATE,
                        Privileges::default(),
                    )?))
        {
            return Err(Error::RelationPermission("large object", oid.0.to_string()));
        }
        Ok(())
    }

    pub fn read_large_object(
        &self,
        oid: Oid,
        offset: i64,
        length: Option<i64>,
    ) -> Result<Vec<u8>, Error> {
        if !(0..=MAX_SIZE).contains(&offset) || length.is_some_and(|n| n < 0) {
            return Err(Error::InvalidLargeObjectRange);
        }
        let pages = self.writer().read.large_object_pages(oid)?;
        let size = pages
            .last()
            .map_or(0, |p| p.pageno * PAGE + p.data.len() as i64);
        let count = (size - offset).max(0).min(length.unwrap_or(size));
        if count >= 1 << 30 {
            return Err(Error::InvalidLargeObjectRange);
        }
        let mut result = vec![0; count as usize];
        for page in pages {
            let base = page.pageno * PAGE;
            let start = offset.max(base);
            let end = (offset + count).min(base + page.data.len() as i64);
            if start < end {
                result[(start - offset) as usize..(end - offset) as usize]
                    .copy_from_slice(&page.data[(start - base) as usize..(end - base) as usize]);
            }
        }
        Ok(result)
    }

    fn lock_large_object(&self, oid: Oid) -> Result<(), Error> {
        let writer = self.writer();
        if writer.read.get::<LargeObjectMetadata>(oid)?.is_none() {
            return Err(Error::MissingLargeObject(oid.0));
        }
        writer.lock_catalog_row(LargeObjectMetadata::DEF.tablet(writer.read.db), oid)
    }

    pub fn write_large_object(
        &self,
        oid: Oid,
        mut offset: i64,
        mut data: &[u8],
    ) -> Result<(), Error> {
        if offset < 0 || offset > MAX_SIZE - data.len() as i64 {
            return Err(Error::InvalidLargeObjectRange);
        }
        self.lock_large_object(oid)?;
        let writer = self.writer();
        while !data.is_empty() {
            let mut page = LargeObject::page(oid, offset / PAGE);
            let old = writer.read.get::<LargeObject>(page._key)?;
            if let Some(row) = &old {
                page.data.clone_from(&row.data);
            }
            let at = (offset % PAGE) as usize;
            let count = data.len().min(PAGE as usize - at);
            page.data.resize(page.data.len().max(at + count), 0);
            page.data[at..at + count].copy_from_slice(&data[..count]);
            writer.change(old.as_ref(), Some(&page))?;
            offset += count as i64;
            data = &data[count..];
        }
        Ok(())
    }

    pub fn truncate_large_object(&self, oid: Oid, size: i64) -> Result<(), Error> {
        if !(0..=MAX_SIZE).contains(&size) {
            return Err(Error::InvalidLargeObjectRange);
        }
        self.lock_large_object(oid)?;
        let writer = self.writer();
        let mut last = LargeObject::page(oid, size / PAGE);
        let old = writer.read.get::<LargeObject>(last._key)?;
        if let Some(row) = &old {
            last.data.clone_from(&row.data);
        }
        last.data.resize((size % PAGE) as usize, 0);
        writer.change(old.as_ref(), Some(&last))?;
        for page in writer.read.large_object_pages(oid)? {
            if page.pageno > last.pageno {
                writer.remove(&page)?;
            }
        }
        Ok(())
    }
}
