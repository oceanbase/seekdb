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

//! Translate between compact executor slots, not catalog attnums. A new
//! partition does not inherit dropped attributes or storage generations.
use super::*;
use row_store::RowCodec;
use sql_types::RowLayout;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;
use values::Row;

#[derive(PartialEq, Eq)]
struct Field<'a> {
    name: &'a [u8],
    id: u64,
    visible: bool,
    locator: bool,
    required: bool,
    ty: Option<sql_types::SqlType>,
}

fn stored(schema: &VersionedColumns) -> impl Iterator<Item = Field<'_>> + Clone {
    schema
        .columns
        .iter()
        .filter(|c| c.lifetime.contains(schema.generation))
        .map(|c| {
            let d = &c.definition;
            Field {
                name: &d.name,
                id: d.storage.id,
                visible: d.visible,
                locator: d.key_position == 1,
                required: !d.nullable,
                ty: d.sql_type.clone(),
            }
        })
}

fn bound(codec: &RowCodec) -> impl Iterator<Item = Field<'_>> + Clone {
    codec.columns().iter().enumerate().map(|(slot, c)| Field {
        locator: slot == codec.primary_slot(),
        name: &c.name,
        id: c.id,
        visible: c.visibility == catalog_types::ColumnVisibility::Visible,
        required: !c.column_type.nullable,
        ty: Some(c.column_type.sql_type.clone()),
    })
}

enum Mismatch<'a> {
    Missing(&'a [u8]),
    Extra(&'a [u8]),
    Type(&'a [u8]),
    Collation(&'a [u8]),
    Nullable(&'a [u8]),
    Locator,
}

impl Mismatch<'_> {
    fn diagnostic(self, parent: &str, child: &str) -> Error {
        let text = |name: &[u8]| String::from_utf8_lossy(name).into_owned();
        Error::PartitionColumnMismatch(match self {
            Self::Missing(col) => format!(r#"child table is missing column "{}""#, text(col)),
            Self::Extra(col) => return Error::ExtraPartitionColumn {
                table: child.into(), column: text(col), parent: parent.into(),
            },
            Self::Collation(col) => return Error::PartitionCollationMismatch {
                child: child.into(), column: text(col),
            },
            Self::Type(col) => format!(
                r#"child table "{child}" has different type for column "{}""#,
                text(col)
            ),
            Self::Nullable(col) => format!(
                r#"column "{}" in child table "{child}" must be marked NOT NULL"#,
                text(col)
            ),
            Self::Locator => return Error::UnsupportedConstraint,
        })
    }
}

pub(crate) struct AttributeMap {
    reordered: bool,
    // A partitioned parent can expose a synthetic hidden slot without the
    // leaf storing one. It must never receive a user column as its value.
    virtual_locator: Option<usize>,
    to_leaf: Vec<usize>,
    to_parent: Vec<usize>,
    ids: BTreeMap<u64, u64>,
}

impl AttributeMap {
    fn build<'a>(
        parent: impl Iterator<Item = Field<'a>> + Clone,
        child: impl Iterator<Item = Field<'a>> + Clone,
    ) -> std::result::Result<Option<Self>, Mismatch<'a>> {
        if parent.clone().eq(child.clone()) {
            return Ok(None);
        }
        let columns: Vec<_> = child.collect();
        let locator = columns.iter().enumerate().find(|(_, c)| c.locator && c.visible);
        let mut by_name: BTreeMap<_, _> = columns.iter()
            .enumerate()
            .map(|(i, c)| ((c.visible, c.name), i))
            .collect();
        let mut virtual_locator = None;
        let mut to_parent = vec![0; columns.len()];
        let mut ids = BTreeMap::new();
        let mut to_leaf = Vec::with_capacity(by_name.len());
        for (slot, p) in parent.enumerate() {
            if !p.visible && p.locator {
                if let Some((index, c)) = locator {
                    // A hidden parent locator has no SQL column counterpart.
                    // The leaf uses its own primary column for row identity.
                    virtual_locator = Some(slot);
                    ids.insert(p.id, c.id);
                    to_leaf.push(index);
                    continue;
                }
            }
            let index = by_name.remove(&(p.visible, p.name)).ok_or(if p.visible {
                Mismatch::Missing(p.name)
            } else {
                Mismatch::Locator
            })?;
            let c = &columns[index];
            if p.ty != c.ty {
                if let (Some(parent), Some(child)) = (&p.ty, &c.ty) {
                    if parent.oid() == child.oid() && parent.typmod() == child.typmod() && parent.collation_oid() != child.collation_oid() {
                        return Err(Mismatch::Collation(p.name));
                    }
                }
                return Err(Mismatch::Type(p.name));
            }
            if p.required && !c.required {
                return Err(Mismatch::Nullable(p.name));
            }
            to_leaf.push(index);
            to_parent[index] = slot;
            ids.insert(p.id, c.id);
        }
        if let Some(index) = by_name.into_values().min() {
            return Err(Mismatch::Extra(columns[index].name));
        }
        Ok(Some(Self {
            virtual_locator,
            reordered: !to_leaf.iter().copied().eq(0..to_leaf.len()),
            to_leaf,
            to_parent,
            ids,
        }))
    }

    // A parent expression only needs the inherited subset of a row.
    // Partition membership still validates the complete layout separately.
    fn ancestor(parent: &RowCodec, child: &RowCodec) -> Result<Self> {
        let mut to_leaf = Vec::new();
        let mut ids = BTreeMap::new();
        let mut virtual_locator = None;
        for attr in bound(parent) {
            let slot = if attr.visible {
                bound(child).position(|c| c.visible && c.name == attr.name && c.ty == attr.ty)
                    .ok_or(Error::InvalidCatalog)?
            } else {
                if child.columns()[child.primary_slot()].visibility == catalog_types::ColumnVisibility::Visible {
                    virtual_locator = Some(to_leaf.len());
                }
                child.primary_slot()
            };
            ids.insert(attr.id, child.columns()[slot].id);
            to_leaf.push(slot);
        }
        Ok(Self { reordered: true, virtual_locator, to_leaf, to_parent: Vec::new(), ids })
    }

    pub(crate) fn project_expression(
        parent: &Relation,
        child: &Relation,
        value: query::Expr,
        resolver: &crate::Resolver<'_, '_>,
    ) -> Result<query::Expr> {
        let map = Self::ancestor(parent.codec(), child.codec())?;
        query::codec::project_expression(child.oid(), value, &map.ids, resolver)
            .map_err(|_| Error::InvalidCatalog)
    }

    pub(crate) fn validate(
        parent: &VersionedColumns,
        child: &VersionedColumns,
        parent_name: &str,
        child_name: &str,
    ) -> Result<()> {
        Self::build(stored(parent), stored(child))
            .map(|_| ())
            .map_err(|m| m.diagnostic(parent_name, child_name))
    }
}

impl PartitionMap {
    fn remap(&mut self, mapping: &AttributeMap) -> Result<()> {
        if mapping.reordered {
            for source in &mut self.sources {
                source.remap(&mapping.to_leaf, &mapping.to_parent)?;
            }
        }
        Ok(())
    }

    // A branch can impose stricter nullability than the relation named
    // in the query. Validate in inheritance order, then invert the slots.
    pub(super) fn use_root_layout(
        &mut self,
        root: &RowCodec,
        branch: &VersionedColumns,
    ) -> Result<()> {
        if let Some(mapping) = AttributeMap::build(bound(root), stored(branch))
            .map_err(|_| Error::InvalidCatalog)?
            .filter(|m| m.reordered)
        {
            for source in &mut self.sources {
                source.remap(&mapping.to_parent, &mapping.to_leaf)?;
            }
        }
        Ok(())
    }

    pub(crate) fn constrain_leaf(
        mut self,
        schema: &VersionedColumns,
        leaf: &RowCodec,
    ) -> Result<Self> {
        if let Some(mapping) =
            AttributeMap::build(stored(schema), bound(leaf)).map_err(|_| Error::InvalidCatalog)?
        {
            self.remap(&mapping)?;
        }
        Ok(self)
    }
}

impl PartitionEdit {
    pub fn validation_map(&self, leaf: &Table) -> Result<Cow<'_, PartitionMap>> {
        let mut map = Cow::Borrowed(&self.map);
        if let Some(mapping) = AttributeMap::build(stored(&self.schema), stored(leaf.schema()))
            .map_err(|_| Error::InvalidCatalog)?
        {
            map.to_mut().remap(&mapping)?;
        }
        Ok(map)
    }

    pub fn new_leaf_schema(&self) -> Result<VersionedColumns> {
        let mut columns = Vec::new();
        let mut id = catalog_types::change::FIRST_USER_COLUMN_ID;
        for column in &self.schema.columns {
            if !column.lifetime.contains(self.schema.generation) {
                continue;
            }
            let mut def = column.definition.clone();
            // An empty partition has no historical NULLs. Its physical
            // layout must agree with the validated constraint on CREATE.
            if def.has_unvalidated_not_null() {
                def.not_null_validated = true;
            }
            if def.visible {
                def.id = id;
                def.storage.id = id.try_into()?;
                id = id.checked_add(1).ok_or(Error::IdExhausted)?;
            }
            // Generated expressions contain relation-local attribute IDs.
            // Rebind them after the new relation gets its own OID.
            if def.generated {
                def.generated = false;
                def.storage.current_default.clear();
                def.storage.has_current_default = false;
                def.storage.current_default_is_expression = false;
            }
            def.storage.has_original_default = false;
            def.storage.original_default.clear();
            columns.push(def);
        }
        Ok(VersionedColumns::initial(columns))
    }
}

impl Relation {
    /// Ordinary children may expose additional local columns. A hidden
    /// locator is not an inherited SQL column and never appears in SELECT *.
    pub fn inherited_slots(&self, parent: &Relation) -> Result<Vec<usize>> {
        Ok(AttributeMap::ancestor(parent.codec(), self.codec())?.to_leaf)
    }

    pub(crate) fn under_ancestor(mut self, parent: &RowCodec) -> Result<Self> {
        self.mapping = Some(Arc::new(AttributeMap::ancestor(parent, self.codec())?));
        Ok(self)
    }

    pub(crate) fn under_parent(mut self, parent: &RowCodec) -> Result<Self> {
        self.mapping = AttributeMap::build(bound(parent), bound(self.codec()))
            .map_err(|_| Error::InvalidCatalog)?
            .map(Arc::new);
        Ok(self)
    }

    /// A changed physical attribute number (including a dropped column)
    /// requires tuple conversion even when the live fields keep their order.
    pub fn converts_partition_row(&self) -> bool {
        self.mapping.as_ref().is_some_and(|m| m.reordered || m.ids.iter().any(|(k, v)| k != v))
    }

    pub fn leaf_slots<'a>(&self, slots: &'a [usize]) -> Result<Cow<'a, [usize]>> {
        let Some(mapping) = self.mapping.as_ref().filter(|m| m.reordered) else {
            return Ok(Cow::Borrowed(slots));
        };
        Ok(Cow::Owned(
            slots
                .iter()
                .map(|s| {
                    mapping
                        .to_leaf
                        .get(*s)
                        .copied()
                        .ok_or(Error::InvalidCatalog)
                })
                .collect::<Result<_>>()?,
        ))
    }

    pub fn leaf_ids<'a>(&self, ids: &'a [u64]) -> Result<Cow<'a, [u64]>> {
        let Some(mapping) = &self.mapping else {
            return Ok(Cow::Borrowed(ids));
        };
        Ok(Cow::Owned(
            ids.iter()
                .map(|id| mapping.ids.get(id).copied().ok_or(Error::InvalidCatalog))
                .collect::<Result<_>>()?,
        ))
    }

    pub fn leaf_values<'a>(&self, values: &'a [ScalarValue]) -> Result<Cow<'a, [ScalarValue]>> {
        let Some(mapping) = self.mapping.as_ref().filter(|m| m.reordered) else {
            return Ok(Cow::Borrowed(values));
        };
        Ok(Cow::Owned(
            mapping
                .to_parent
                .iter()
                .map(|slot| values.get(*slot).cloned().ok_or(Error::InvalidCatalog))
                .collect::<Result<_>>()?,
        ))
    }

    /// Project the stored row back to the trigger's target column order.
    pub fn parent_values<'a>(&self, values: &'a [ScalarValue]) -> Result<Cow<'a, [ScalarValue]>> {
        let Some(mapping) = self.mapping.as_ref().filter(|m| m.reordered) else {
            return Ok(Cow::Borrowed(values));
        };
        Ok(Cow::Owned(
            mapping.to_leaf.iter().enumerate()
                .map(|(position, slot)| if mapping.virtual_locator == Some(position) {
                    Ok(ScalarValue::bigint(0))
                } else {
                    values.get(*slot).cloned().ok_or(Error::InvalidCatalog)
                })
                .collect::<Result<_>>()?,
        ))
    }

    pub fn parent_row<'a>(&self, layout: &'a RowLayout, row: Row) -> Result<Row> {
        let Some(mapping) = &self.mapping else {
            return Ok(row);
        };
        let mut input = row.into_values();
        if mapping.to_parent.is_empty() || mapping.to_leaf.len() > mapping.to_parent.len() {
            let values = self.parent_values(&input)?.into_owned();
            return Row::new(layout, values).map_err(|_|Error::InvalidCatalog);
        }
        if !mapping.reordered {
            return Row::new(layout, input).map_err(|_| Error::InvalidCatalog);
        }
        let values = mapping
            .to_leaf
            .iter()
            .map(|i| {
                input
                    .get_mut(*i)
                    .map(|v| std::mem::replace(v, ScalarValue::NULL))
                    .ok_or(Error::InvalidCatalog)
            })
            .collect::<Result<_>>()?;
        Row::new(layout, values).map_err(|_| Error::InvalidCatalog)
    }
}
