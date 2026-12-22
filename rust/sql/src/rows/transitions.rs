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

use super::{Access, ReadTable, Source};
use catalog::{Relation, TableName, TransitionNames, TriggerEvent};
use catalog_types::ColumnVisibility;
use executor::{MemoryBudget, MemoryLimit, Reservation};
use std::{borrow::Cow, sync::Arc};
use values::ScalarValue;

type Images = Arc<Vec<Vec<ScalarValue>>>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Image {
    Old,
    New,
}

pub(super) enum AfterImage {
    Stored(Vec<ScalarValue>),
    Transition(usize),
}

pub(crate) struct TransitionRows<'a> {
    memory: Reservation<'a>,
    old: Option<Images>,
    new: Option<Images>,
    projection: Vec<usize>,
}

impl<'a> TransitionRows<'a> {
    pub(super) fn new(budget: &'a MemoryBudget) -> Self {
        Self {
            memory: budget.reserve(),
            old: None,
            new: None,
            projection: Vec::new(),
        }
    }

    pub fn bind(
        &mut self,
        root: &Relation,
        table: &Relation,
        event: TriggerEvent,
    ) -> error::Result<()> {
        for action in root
            .statement_triggers(event, false)
            .chain(table.row_triggers(event))
        {
            for (name, images) in [
                (&action.transitions.old, &mut self.old),
                (&action.transitions.new, &mut self.new),
            ] {
                if name.is_some() && images.is_none() {
                    self.memory
                        .grow(size_of::<Vec<Vec<ScalarValue>>>() + 2 * size_of::<usize>())?;
                    *images = Some(Arc::default());
                }
            }
        }
        if self.old.is_some() || self.new.is_some() {
            self.projection.clear();
            for column in root
                .codec()
                .columns()
                .iter()
                .filter(|c| c.visibility == ColumnVisibility::Visible)
            {
                let slot = table
                    .codec()
                    .columns()
                    .iter()
                    .position(|c| {
                        c.name == column.name && c.visibility == ColumnVisibility::Visible
                    })
                    .ok_or(catalog::Error::InvalidCatalog)?;
                self.memory.reserve_slot(&mut self.projection)?;
                self.projection.push(slot);
            }
        }
        Ok(())
    }

    pub(super) fn capture(
        &mut self,
        table: &Relation,
        image: Image,
        row: Option<&[ScalarValue]>,
        after: Option<&mut Reservation<'_>>,
    ) -> error::Result<Option<AfterImage>> {
        let Some(row) = row else {
            return Ok(None);
        };
        let images = match image {
            Image::Old => &mut self.old,
            Image::New => &mut self.new,
        };
        if let Some(images) = images {
            let rows = Arc::get_mut(images).ok_or_else(sql_error::invalid_row)?;
            let slots = table.leaf_slots(&self.projection)?;
            self.memory.reserve_slot(rows)?;
            let index = rows.len();
            rows.push(retain(slots.iter().map(|&i| &row[i]), &mut self.memory)?);
            if let Some(memory) = after {
                // Ordinary inheritance children can have fields absent from the root projection.
                let visible = table
                    .codec()
                    .columns()
                    .iter()
                    .filter(|c| c.visibility == ColumnVisibility::Visible)
                    .count();
                if visible != slots.len() {
                    return Ok(Some(AfterImage::Stored(retain(row.iter(), memory)?)));
                }
                return Ok(Some(AfterImage::Transition(index)));
            }
            return Ok(None);
        }
        after
            .map(|memory| retain(row.iter(), memory).map(AfterImage::Stored))
            .transpose()
    }

    pub(super) fn resolve<'r>(
        &'r self,
        table: &Relation,
        image: Image,
        saved: &'r Option<AfterImage>,
    ) -> error::Result<Option<Cow<'r, [ScalarValue]>>> {
        let index = match saved {
            None => return Ok(None),
            Some(AfterImage::Stored(row)) => return Ok(Some(Cow::Borrowed(row))),
            Some(AfterImage::Transition(index)) => *index,
        };
        let values = self
            .images(image)?
            .get(index)
            .ok_or_else(sql_error::invalid_row)?;
        let slots = table.leaf_slots(&self.projection)?;
        let width = table.codec().columns().len();
        if slots.len() == width && slots.iter().copied().eq(0..width) {
            return Ok(Some(Cow::Borrowed(values)));
        }
        let mut row = vec![ScalarValue::NULL; width];
        for (&slot, value) in slots.iter().zip(values) {
            row[slot] = value.clone();
        }
        Ok(Some(Cow::Owned(row)))
    }

    fn images(&self, image: Image) -> error::Result<&Images> {
        match image {
            Image::Old => &self.old,
            Image::New => &self.new,
        }
        .as_ref()
        .ok_or_else(sql_error::invalid_row)
    }

    pub fn scope(
        &self,
        table: &Relation,
        names: &TransitionNames,
    ) -> Option<Arc<TransitionTables>> {
        if names.old.is_none() && names.new.is_none() {
            return None;
        }
        let mut columns = table.metadata();
        columns.has_triggers = false;
        columns
            .columns
            .retain(|c| c.visibility == ColumnVisibility::Visible);
        Some(Arc::new(TransitionTables {
            names: names.clone(),
            columns,
            old: self.old.clone(),
            new: self.new.clone(),
        }))
    }
}

pub(crate) struct TransitionTables {
    names: TransitionNames,
    columns: catalog_types::Table,
    old: Option<Images>,
    new: Option<Images>,
}

impl TransitionTables {
    pub(crate) fn columns(&self) -> &[catalog_types::Column] {
        &self.columns.columns
    }

    pub fn lookup(&self, name: TableName<'_>) -> Option<Image> {
        if !name.schema.is_empty() {
            return None;
        }
        if self.names.old.as_deref() == Some(name.table) {
            Some(Image::Old)
        } else if self.names.new.as_deref() == Some(name.table) {
            Some(Image::New)
        } else {
            None
        }
    }

    pub(super) fn scan(&self, image: Image) -> error::Result<super::scan::BaseRead> {
        let rows = match image {
            Image::Old => &self.old,
            Image::New => &self.new,
        }
        .clone()
        .ok_or_else(sql_error::invalid_row)?;
        let layout = sql_types::RowLayout::new(
            self.columns
                .columns
                .iter()
                .map(|c| c.column_type.clone())
                .collect(),
        );
        Ok(super::scan::BaseRead::Virtual { layout, rows })
    }
}

impl Access<'_> {
    pub(super) fn transition_table(&self, name: TableName<'_>) -> Option<ReadTable<Source>> {
        let tables = self.transitions.as_ref()?;
        let image = tables.lookup(name)?;
        let columns = tables.columns.clone();
        let version = catalog::RelationVersion {
            oid: columns.id,
            revision: columns.version,
        };
        Some(ReadTable {
            handle: Source::Transition(version, image),
            name: name.table.as_bytes().to_vec(),
            slots: columns.columns.iter().map(|c| c.id).collect(),
            columns,
            primary_key: None,
            ordinary_columns: true,
            fulltext_columns: false,
            virtuals: Default::default(),
        })
    }
}

fn retain<'a>(
    values: impl ExactSizeIterator<Item = &'a ScalarValue> + Clone,
    memory: &mut Reservation<'_>,
) -> error::Result<Vec<ScalarValue>> {
    let len = values.len();
    let bytes = values
        .clone()
        .fold(len.saturating_mul(size_of::<ScalarValue>()), |n, value| {
            n.saturating_add(value.retained_payload_bytes())
        });
    memory.grow(bytes)?;
    let mut row = Vec::new();
    row.try_reserve_exact(len).map_err(|_| MemoryLimit)?;
    memory.grow((row.capacity() - len).saturating_mul(size_of::<ScalarValue>()))?;
    row.extend(values.cloned());
    Ok(row)
}
