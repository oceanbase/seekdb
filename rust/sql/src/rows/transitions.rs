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
use std::sync::Arc;
use values::ScalarValue;

type Images = Arc<Vec<Vec<ScalarValue>>>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Image {
    Old,
    New,
}

#[derive(Default)]
pub(crate) struct TransitionRows {
    old: Option<Images>,
    new: Option<Images>,
    projection: Vec<usize>,
}

impl TransitionRows {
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
            if action.transitions.old.is_some() {
                self.old.get_or_insert_with(Default::default);
            }
            if action.transitions.new.is_some() {
                self.new.get_or_insert_with(Default::default);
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
                self.projection.push(slot);
            }
        }
        Ok(())
    }

    pub fn capture(
        &mut self,
        table: &Relation,
        old: Option<&[ScalarValue]>,
        new: Option<&[ScalarValue]>,
    ) -> error::Result<()> {
        for (images, row) in [(&mut self.old, old), (&mut self.new, new)] {
            if let (Some(images), Some(row)) = (images, row) {
                Arc::make_mut(images).push(
                    table
                        .leaf_slots(&self.projection)?
                        .iter()
                        .map(|&slot| row[slot].clone())
                        .collect(),
                );
            }
        }
        Ok(())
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
