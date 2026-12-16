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

//! Per-attribute planner settings are independent of column layout and stored data.
use super::*;

#[derive(Clone, Copy)]
pub enum AttributeColumn<'a> {
    Name(&'a str),
    Number(i16),
}

pub enum AttributeSetting<'a> {
    Statistics(i64),
    Options(Vec<RelationOption<'a>>),
}

pub struct AttributeChange<'a> {
    pub column: AttributeColumn<'a>,
    pub setting: AttributeSetting<'a>,
    pub index: bool,
}

impl CatalogEdit<'_> {
    pub fn alter_attribute_settings(
        &self,
        name: TableName<'_>,
        expected: Oid,
        changes: &[AttributeChange<'_>],
    ) -> Result<(), Error> {
        let class = self.lock_definition(
            name,
            &["r", "p", "i", "I"],
            catalog_storage::ObjectLockMode::ShareUpdateExclusive,
        )?;
        if class.oid != expected {
            return Err(Error::Transaction(error::transaction::Failure::StaleSchema));
        }
        let w = self.writer();
        let index = matches!(class.relkind.as_str(), "i" | "I")
            .then(|| w.read.require::<IndexEntry>(class.oid))
            .transpose()?;
        let before = w.read.attributes(class.oid)?;
        let mut after = before.clone();
        for change in changes {
            if change.index && index.is_none() {
                return Err(Error::WrongObjectType);
            }
            let attr = match change.column {
                AttributeColumn::Name(column) => after
                    .iter_mut()
                    .find(|a| a.attisdropped == 0 && a.attname == column)
                    .ok_or_else(|| Error::UnknownAttribute(column.into(), name.table.into()))?,
                AttributeColumn::Number(_) if index.is_none() => {
                    return Err(Error::NumberedTableColumn)
                }
                AttributeColumn::Number(n) => after
                    .iter_mut()
                    .find(|a| a.attnum == i64::from(n) && a.attisdropped == 0)
                    .ok_or_else(|| Error::UnknownAttributeNumber(n, name.table.into()))?,
            };
            if let Some(key) = &index {
                if attr.attnum > key.indnkeyatts {
                    return Err(Error::IncludedColumnStatistics(attr.attname.clone(), name.table.into()));
                }
                if key
                    .indkey
                    .split_ascii_whitespace()
                    .nth((attr.attnum - 1) as usize)
                    != Some("0")
                {
                    return Err(Error::IndexColumnStatistics(
                        attr.attname.clone(),
                        name.table.into(),
                    ));
                }
            }
            match &change.setting {
                AttributeSetting::Statistics(target) => {
                    attr.attstattarget = (*target >= 0).then_some((*target).min(10000));
                }
                AttributeSetting::Options(changes) => {
                    if index.is_some() {
                        return Err(Error::WrongObjectType);
                    }
                    attr.attoptions = options::apply(attr.attoptions.as_deref(), changes)?;
                }
            }
        }
        for (old, new) in before.iter().zip(&after) {
            if old != new {
                w.change(Some(old), Some(new))?;
            }
        }
        Ok(())
    }
}
