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

use crate::read::{copy_text, Revision};
use crate::{CatalogTable, Error, ProjectedRow, ReadStatement, Result};

#[derive(Clone, Copy)]
pub enum Layout {
    Partitioned,
    Subpartitioned { template: bool },
}

#[derive(Clone, Copy)]
pub struct Table {
    pub id: u64,
    pub truncate_version: i64,
    pub layout: Layout,
}

pub struct Partition {
    pub id: i64,
    pub version: i64,
    pub index: i64,
    pub name: Vec<u8>,
    pub range_bound: Option<Vec<u8>>,
    pub list_values: Option<Vec<u8>>,
    pub tablet_id: i64,
    pub kind: i64,
}

pub struct Parent {
    pub partition: Partition,
    pub declared_children: i64,
    pub children: Vec<Partition>,
}

pub struct Topology {
    pub table: u64,
    pub parents: Vec<Parent>,
    pub template: Vec<Partition>,
}

/// Resolve the live partition hierarchy in one statement. Template definitions
/// survive a table truncate, while persisted parents and children start at the
/// truncate version. A deleted revision suppresses its earlier live revisions.
pub fn read_topologies(
    statement: &ReadStatement<'_>,
    cutoff: i64,
    tables: &[Table],
) -> Result<Vec<Topology>> {
    read_topology_batch(statement, cutoff, tables, cutoff == i64::MAX)
}

/// A point lookup follows the history rules even at the maximum cutoff.
pub(crate) fn historical_topology(
    statement: &ReadStatement<'_>,
    cutoff: i64,
    table: Table,
) -> Result<Topology> {
    read_topology_batch(statement, cutoff, &[table], false)?
        .pop()
        .ok_or(Error::Unexpected)
}

fn read_topology_batch(
    statement: &ReadStatement<'_>,
    cutoff: i64,
    tables: &[Table],
    current: bool,
) -> Result<Vec<Topology>> {
    if cutoff <= 0 {
        return Err(Error::InvalidArgument);
    }
    let mut tables = tables.to_vec();
    tables.sort_unstable_by_key(|table| table.id);
    tables.dedup_by_key(|table| table.id);
    let mut topologies = Vec::with_capacity(tables.len());
    for table in &tables {
        if table.truncate_version > cutoff {
            return Err(Error::Unexpected);
        }
        let parents = read_group(statement, table, cutoff, current, Group::Parents)?
            .into_iter()
            .map(|entry| Parent {
                partition: entry.partition,
                declared_children: entry.link,
                children: Vec::new(),
            })
            .collect();
        topologies.push(Topology {
            table: table.id,
            parents,
            template: Vec::new(),
        });
    }
    for (table, topology) in tables.iter().zip(&mut topologies) {
        if let Layout::Subpartitioned { template: true } = table.layout {
            topology.template = read_group(statement, table, cutoff, current, Group::Template)?
                .into_iter()
                .map(|entry| entry.partition)
                .collect();
        }
    }
    for (table, topology) in tables.iter().zip(&mut topologies) {
        if let Layout::Subpartitioned { .. } = table.layout {
            for child in read_group(statement, table, cutoff, current, Group::Children)? {
                let parent = topology
                    .parents
                    .binary_search_by_key(&child.link, |parent| parent.partition.id)
                    .map_err(|_| Error::Unexpected)?;
                topology.parents[parent].children.push(child.partition);
            }
        }
    }
    Ok(topologies)
}

#[derive(Clone, Copy)]
enum Group {
    Parents,
    Template,
    Children,
}

struct Entry {
    partition: Partition,
    // For parents this is the declared child count. For actual children it is
    // the parent identity. Template entries have neither.
    link: i64,
}

impl Group {
    fn source(self, current: bool) -> CatalogTable {
        match (self, current) {
            (Self::Parents, true) => CatalogTable::Partitions,
            (Self::Parents, false) => CatalogTable::PartitionHistory,
            (Self::Template, true) => CatalogTable::PartitionTemplate,
            (Self::Template, false) => CatalogTable::PartitionTemplateHistory,
            (Self::Children, true) => CatalogTable::Subpartitions,
            (Self::Children, false) => CatalogTable::SubpartitionHistory,
        }
    }

    fn fields(self) -> &'static [&'static str] {
        match self {
            Self::Parents => &[
                "part_id",
                "schema_version",
                "part_idx",
                "part_name",
                "b_high_bound_val",
                "b_list_val",
                "tablet_id",
                "partition_type",
                "sub_part_num",
                "is_deleted",
            ],
            Self::Template => &[
                "sub_part_id",
                "schema_version",
                "sub_part_idx",
                "sub_part_name",
                "b_high_bound_val",
                "b_list_val",
                "is_deleted",
            ],
            Self::Children => &[
                "sub_part_id",
                "schema_version",
                "sub_part_idx",
                "sub_part_name",
                "b_high_bound_val",
                "b_list_val",
                "tablet_id",
                "partition_type",
                "part_id",
                "is_deleted",
            ],
        }
    }

    fn key(self, row: &ProjectedRow<'_>) -> Result<(i64, i64)> {
        let parent = match self {
            Self::Children => required_integer(row, 8)?,
            _ => 0,
        };
        Ok((parent, required_integer(row, 0)?))
    }

    fn decode(self, row: &ProjectedRow<'_>, key: (i64, i64), version: i64) -> Result<Entry> {
        let (tablet_id, kind, link) = match self {
            Self::Parents => (
                row.integer(6)?.unwrap_or_default(),
                row.integer(7)?.unwrap_or_default(),
                required_integer(row, 8)?,
            ),
            Self::Template => (0, 0, 0),
            Self::Children => (
                row.integer(6)?.unwrap_or_default(),
                row.integer(7)?.unwrap_or_default(),
                key.0,
            ),
        };
        Ok(Entry {
            partition: Partition {
                id: key.1,
                version,
                index: row.integer(2)?.unwrap_or(-1),
                name: copy_text(row.bytes(3)?.ok_or(Error::NullValue)?)?,
                range_bound: row.bytes(4)?.map(copy_text).transpose()?,
                list_values: row.bytes(5)?.map(copy_text).transpose()?,
                tablet_id,
                kind,
            },
            link,
        })
    }
}

fn read_group(
    statement: &ReadStatement<'_>,
    table: &Table,
    cutoff: i64,
    current: bool,
    group: Group,
) -> Result<Vec<Entry>> {
    let fields = group.fields();
    let deleted = fields.len() - 1;
    let projection = if current { &fields[..deleted] } else { fields };
    let lower = match group {
        Group::Template => i64::MIN,
        _ => table.truncate_version,
    };
    let prefix = i64::try_from(table.id).map_err(|_| Error::InvalidArgument)?;
    statement.collect_latest_per_key(group.source(current), prefix, projection, |row| {
        // SQL did not select history rows with a NULL revision.
        let Some(version) = row.integer(1)? else {
            return if current {
                Err(Error::NullValue)
            } else {
                Ok(None)
            };
        };
        if !current && !(lower..=cutoff).contains(&version) {
            return Ok(None);
        }
        let key = group.key(&row)?;
        // The current-catalog projection only reads children of partition zero.
        if current && matches!(group, Group::Children) && key.0 != 0 {
            return Ok(None);
        }
        let value = if !current && required_integer(&row, deleted)? != 0 {
            None
        } else {
            Some(group.decode(&row, key, version)?)
        };
        Ok(Some(Revision { key, value }))
    })
}

fn required_integer(row: &ProjectedRow<'_>, index: usize) -> Result<i64> {
    row.integer(index)?.ok_or(Error::NullValue)
}
