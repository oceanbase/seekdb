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

//! Comments belong to object addresses. Column numbers survive renames
//! and cannot move when a different attribute is dropped.
use super::*;

pub enum CommentTarget<'a> {
    Table,
    Sequence,
    Column(&'a str),
    Index,
    Constraint(&'a str),
}

impl CatalogEdit<'_> {
    pub fn stage_comment(
        &self,
        name: TableName<'_>,
        target: CommentTarget<'_>,
        text: Option<&str>,
    ) -> Result<(), Error> {
        let w = self.writer();
        let kinds: &[&str] = match target {
            CommentTarget::Sequence => &["S"],
            CommentTarget::Index => &["i", "I"],
            CommentTarget::Column(_) => &["r", "p", "v"],
            CommentTarget::Table | CommentTarget::Constraint(_) => &["r", "p"],
        };
        let class =
            self.lock_definition(name, kinds, catalog_storage::ObjectLockMode::ShareUpdateExclusive)?;
        let address = match target {
            CommentTarget::Column(column) => {
                let attr = w
                    .read
                    .lookup::<Attribute>(Oid(2658), &relation_name_key(class.oid, column))?
                    .filter(|a| a.attisdropped == 0 && a.attnum > 0)
                    .ok_or_else(|| Error::UnknownAttribute(column.into(), class.relname.clone()))?;
                ObjectAddress::column(class.oid, attr.attnum)?
            }
            CommentTarget::Constraint(name) => {
                let row = w
                    .read
                    .children::<Constraint>(Oid(2665), class.oid)?
                    .into_iter()
                    .find(|c| c.conname == name)
                    .ok_or(Error::ConstraintNotFound)?;
                ObjectAddress::constraint(row.oid)
            }
            CommentTarget::Table | CommentTarget::Index | CommentTarget::Sequence => ObjectAddress::relation(class.oid),
        };
        w.set_comment(address, text)
    }
}

impl Writer<'_> {
    pub(super) fn set_comment(self, address: ObjectAddress, text: Option<&str>) -> Result<(), Error> {
        let w = self;
        let old = w.read.get::<Description>(address.description_key())?;
        let new = text.filter(|s| !s.is_empty()).map(|s| Description {
            _key: address.description_key(),
            objoid: address.object_id,
            classoid: address.class_id,
            objsubid: i64::from(address.sub_id),
            description: s.to_string(),
        });
        if old != new {
            w.change(old.as_ref(), new.as_ref())?;
        }
        Ok(())
    }
}

impl ObjectAddress {
    pub(crate) fn description_key(self) -> i64 {
        (i64::from(self.object_id) << 16) | i64::from(self.sub_id)
    }
}

impl Writer<'_> {
    pub(super) fn remove_comments(self, address: ObjectAddress) -> Result<(), Error> {
        if address.sub_id != 0 {
            if let Some(comment) = self.read.get::<Description>(address.description_key())? {
                self.remove(&comment)?;
            }
        } else {
            for comment in self
                .read
                .children::<Description>(Oid(2675), address.object_id)?
            {
                if comment.classoid == address.class_id {
                    self.remove(&comment)?;
                }
            }
        }
        Ok(())
    }
}
