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

//! The physical half of a KV instance. Each published root owns its immutable
//! SSTables; replacing that root does not invalidate readers of the old one.

mod manifest;
mod view;

use crate::{Error, Result};
use file_io::{DirectoryDurability, DirectorySyncSummary};
use manifest::{sync_dir, write_file, Manifest};
use sstable::{RowWriter, Sstable, Writer};
use std::{
    fs::{self, File},
    ops::Bound,
    path::{Path, PathBuf},
    sync::Arc,
};
use storage_io::{BlockConfig, BlockFile, FileSize, GrowthPolicy, SpaceBudget, UnmarkedBlockFile};
use transaction::{
    CommittedRows, FrozenRowVersion, FrozenTabletData, TabletFreezeBoundary, TabletId,
    TabletPublication,
};
use view::Merge;
pub(super) use view::{DiskScan, View};

pub(super) const DATASET: TabletId = TabletId(1);
pub(super) const DATA_FILE: &str = "data.sst";
pub(super) const MANIFEST: &str = "manifest";
const BLOCK: u64 = 64 * 1024;
// Eight adjacent runs of one tier become one run in the next tier. Lower
// tiers can turn over repeatedly without rewriting a large historical base.
const FANOUT: usize = 8;
const CHECKPOINTS: [&str; 2] = ["checkpoint.0", "checkpoint.1"];

#[derive(Clone)]
struct Table {
    tier: u8,
    data: Arc<Sstable>,
}

pub(super) struct Disk {
    dir: PathBuf,
    file: BlockFile,
    durability: DirectoryDurability,
    view: Arc<View>,
    selected_checkpoint: Option<(usize, u64)>,
    // A manifest replacement can succeed before the directory sync fails.
    // Hold both sets of blocks until this process closes the file.
    uncertain: Option<Arc<View>>,
}

impl Disk {
    pub(super) fn open(
        dir: &Path,
        create: bool,
        durability: DirectoryDurability,
        summary: &mut DirectorySyncSummary,
    ) -> Result<(Self, Option<Vec<u8>>)> {
        let path = dir.join(MANIFEST);
        let manifest = Manifest::read(&path, create)?;
        let config = BlockConfig {
            block_size: BLOCK,
            initial_size: FileSize::Bytes(2 * BLOCK),
            direct_io: false,
            punch_holes: false,
        };
        let data = dir.join(DATA_FILE);
        if manifest.is_none() {
            // Once either checkpoint slot exists this was a published store.
            // Even a separately emptied WAL must not cause its files to be reset.
            for name in CHECKPOINTS {
                if dir.join(name).try_exists()? {
                    return Err(Error::Corrupt("missing manifest for KV checkpoint"));
                }
            }
            if !data.try_exists()? {
                initialize_data(dir, &data, config, durability, summary)?;
            }
        }
        let mut file = UnmarkedBlockFile::open_existing(&data, config)?;
        let mut view = View::default();
        let mut selected_checkpoint = None;
        let mut image = None;
        if let Some(m) = &manifest {
            for &(tier, reference) in &m.tables {
                let table = Sstable::recover(&mut file, DATASET, reference)?;
                if table.has_pending() {
                    return Err(Error::Corrupt("pending KV disk row"));
                }
                view.tables.push(Table {
                    tier,
                    data: Arc::new(table),
                });
            }
            view.coverage = m.coverage;
            selected_checkpoint = m.checkpoint;
            if let Some((slot, hash)) = selected_checkpoint {
                let bytes = fs::read(dir.join(CHECKPOINTS[slot]))?;
                if checksum::crc32c(0, &bytes) != hash {
                    return Err(Error::Corrupt("KV checkpoint checksum"));
                }
                image = Some(bytes);
            }
        }
        let disk = Self {
            dir: dir.to_owned(),
            file: file.finish_marking()?,
            durability,
            view: Arc::new(view),
            selected_checkpoint,
            uncertain: None,
        };
        if manifest.is_none() {
            disk.write_manifest(&disk.view, None, summary)?;
        } else {
            // Finish a previous process's possibly interrupted directory sync
            // before reusing any blocks selected by the superseded manifest.
            sync_dir(dir, durability, summary)?;
            file_io::order_device_writes(&File::open(path)?)?;
        }
        Ok((disk, image))
    }

    pub(super) fn view(&self) -> Arc<View> {
        self.view.clone()
    }

    fn writer(&self) -> Result<RowWriter<'_>> {
        let growth = GrowthPolicy {
            max_bytes: i64::MAX as u64,
            next_bytes: 0,
        };
        let writer = Writer::new_spanning(&self.file, DATASET, growth, SpaceBudget::default())?;
        Ok(RowWriter::new(writer, 8 * 1024)?)
    }

    pub(super) fn publish(
        &mut self,
        boundary: &TabletFreezeBoundary,
        rows: CommittedRows,
        floor: u64,
    ) -> Result<TabletPublication> {
        if self.uncertain.is_some() {
            return Err(Error::Poisoned);
        }
        let expected = self.view.coverage.map_or(0, |p| p.through);
        let position = boundary.applied_position();
        if boundary.tablet_id() != DATASET
            || boundary.lower_exclusive() != expected
            || position.prev_scn <= expected
            || position.curr_lsn == 0
            || self
                .view
                .coverage
                .is_some_and(|c| position.curr_lsn <= c.replay_lsn)
        {
            return Err(Error::Corrupt("discontinuous KV flush"));
        }
        let mut writer = self.writer()?;
        for row in rows {
            let row = row?;
            let FrozenRowVersion::Committed { version } = row.version else {
                return Err(Error::Corrupt("uncommitted KV flush"));
            };
            if version <= expected || version > position.prev_scn {
                return Err(Error::Corrupt("KV version outside flush interval"));
            }
            writer.append_version(&row.key, row.version, &row.data)?;
        }
        let mut tables = self.view.tables.clone();
        if let Some(table) = writer.finish()? {
            tables.push(Table {
                tier: 0,
                data: Arc::new(table),
            });
            // Carry through all full tiers in a single merge, preserving the
            // chronological ordering of the selected version ranges.
            let mut start = tables.len() - 1;
            let mut tier = 0;
            while start >= FANOUT - 1 && tables[start - (FANOUT - 1)].tier == tier {
                tier += 1;
                start -= FANOUT - 1;
            }
            if tier > 0 {
                let replacement = self.compact(&tables[start..], floor, start == 0)?;
                tables.truncate(start);
                if let Some(data) = replacement {
                    tables.push(Table {
                        tier,
                        data: Arc::new(data),
                    });
                }
            }
        }
        let coverage = TabletPublication {
            tablet: DATASET,
            from_exclusive: 0,
            through: position.prev_scn,
            replay_lsn: position.curr_lsn,
        };
        let candidate = Arc::new(View {
            coverage: Some(coverage),
            tables,
        });
        self.install(candidate, self.selected_checkpoint)?;
        Ok(coverage)
    }

    fn compact(
        &self,
        tables: &[Table],
        floor: u64,
        includes_oldest: bool,
    ) -> Result<Option<Sstable>> {
        let mut writer = self.writer()?;
        let mut completed = None;
        for row in Merge::new(tables, (Bound::Unbounded, Bound::Unbounded)) {
            let row = row?;
            if completed.as_ref() == Some(&row.key) {
                continue;
            }
            if row.version <= floor {
                completed = Some(row.key.clone());
                // A tombstone must still hide values in older, unselected runs.
                if row.deleted && includes_oldest {
                    continue;
                }
            }
            let payload = row.payload.read()?;
            let data = if row.deleted {
                FrozenTabletData::Delete(payload)
            } else {
                FrozenTabletData::Value(payload)
            };
            writer.append_version(
                &row.key,
                FrozenRowVersion::Committed {
                    version: row.version,
                },
                &data,
            )?;
        }
        Ok(writer.finish()?)
    }

    pub(super) fn checkpoint(&mut self, image: &[u8]) -> Result<()> {
        if self.uncertain.is_some() {
            return Err(Error::Poisoned);
        }
        let slot = self.selected_checkpoint.map_or(0, |(slot, _)| 1 - slot);
        write_file(
            &self.dir,
            CHECKPOINTS[slot],
            image,
            self.durability,
            &mut DirectorySyncSummary::default(),
        )?;
        self.install(self.view.clone(), Some((slot, checksum::crc32c(0, image))))
    }

    fn install(&mut self, view: Arc<View>, checkpoint: Option<(usize, u64)>) -> Result<()> {
        if let Err(e) = self.write_manifest(&view, checkpoint, &mut DirectorySyncSummary::default())
        {
            self.uncertain = Some(view);
            return Err(e);
        }
        self.view = view;
        self.selected_checkpoint = checkpoint;
        Ok(())
    }

    fn write_manifest(
        &self,
        view: &View,
        checkpoint: Option<(usize, u64)>,
        summary: &mut DirectorySyncSummary,
    ) -> Result<()> {
        let m = Manifest {
            coverage: view.coverage,
            checkpoint,
            tables: view
                .tables
                .iter()
                .map(|t| (t.tier, t.data.reference()))
                .collect(),
        };
        write_file(&self.dir, MANIFEST, &m.encode(), self.durability, summary)
    }
}

/// A crash while extending the initial file can leave an incomplete block
/// header. Only the temporary name exists at that point and opening can retry.
fn initialize_data(
    dir: &Path,
    path: &Path,
    config: BlockConfig,
    durability: DirectoryDurability,
    summary: &mut DirectorySyncSummary,
) -> Result<()> {
    let stage = dir.join("data.sst.init");
    match fs::remove_file(&stage) {
        Ok(()) => (),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    let mut initial_sync = DirectorySyncSummary::default();
    let prepared = UnmarkedBlockFile::open(
        &stage,
        config,
        SpaceBudget::default(),
        durability,
        &mut initial_sync,
    );
    summary.extend(initial_sync);
    drop(prepared?);
    file_io::publish_file(&stage, path)?;
    sync_dir(dir, durability, summary)?;
    file_io::order_device_writes(&File::open(path)?)?;
    Ok(())
}
