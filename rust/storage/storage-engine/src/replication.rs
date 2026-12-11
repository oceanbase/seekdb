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

use std::fs::{self, File};
use std::io::{self, BufReader, BufWriter, Seek, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use file_io::ExclusiveFile;
use tablet_storage::{PhysicalTablet, TableLayout, TabletStore};
use transaction::Checkpoint;
use wal::{BaseInfo, ReadRetention, Stream};

use crate::{
    Error, StorageEngine,
    checkpoint::FILE_NAME as CHECKPOINT,
    startup::{DEMOTED_ROLE, STANDBY_ROLE, lock_instance, replay},
};

/// A checkpoint, its physical roots, and a lease on the following WAL.
pub struct Baseline<'a> {
    image: Checkpoint,
    position: BaseInfo,
    wal_base: BaseInfo,
    roots: Vec<PhysicalTablet>,
    stream: &'a Stream,
    _retention: ReadRetention,
}

/// A durable physical receiver which normal instance startup cannot open for writes.
pub struct Standby {
    directory: PathBuf,
    metadata: storage_metadata::Store,
    layout: TableLayout,
    stream: Stream,
    _lock: ExclusiveFile,
}

impl StorageEngine {
    pub fn capture_baseline(&self) -> Result<Baseline<'_>, Error> {
        let _ddl = self.lock_tablet_lifecycle()?;
        let _checkpoint = self.checkpoint.pin_selection()?;
        // Keep history at the checkpoint available until the physical generation is pinned.
        let _history = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let wal_base = self.stream.applied_segment_boundary().map_err(Error::Wal)?;
        let (roots, image) = self.tablets.capture_with_roots(|| self.engine.checkpoint()).map_err(Error::Tablet)?;
        let image = image.map_err(Error::Transaction)?;
        let position = Checkpoint::inspect_position(image.bytes()).map_err(Error::Transaction)?;
        let retention = self
            .stream
            .retain_for_read(wal_base.curr_lsn)
            .map_err(Error::Wal)?;
        Ok(Baseline {
            image,
            position,
            wal_base,
            roots,
            stream: &self.stream,
            _retention: retention,
        })
    }
}

impl Baseline<'_> {
    /// Seed a new directory. Publish the finished standby atomically, without replacing any node.
    pub fn seed(
        &self,
        destination: &Path,
        layout: TableLayout,
        open_metadata: impl FnOnce(&Path, bool) -> Result<storage_metadata::Store, Error>,
    ) -> Result<(), Error> {
        let name = destination.file_name().ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "standby directory has no name")
        })?;
        let parent = destination
            .parent()
            .filter(|path| !path.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .canonicalize()?;
        let stage = tempfile::Builder::new()
            .prefix(".standby-")
            .tempdir_in(&parent)?;
        let directory = stage.path();

        let tablet_path = directory.join("tablet");
        let metadata = open_metadata(&tablet_path, true)?;
        let tablets = TabletStore::open_with_layout(
            &tablet_path, metadata, layout, file_io::DirectoryDurability::Required, &mut Default::default(),
        ).map_err(Error::Tablet)?;
        for root in &self.roots {
            let mut image = tempfile::tempfile_in(directory)?;
            root.write_image(
                BufWriter::new(&mut image),
                self.image.replay_scn(),
                self.image.replay_lsn(),
            )
            .map_err(Error::Tablet)?;
            image.rewind()?;
            tablets
                .read_image(root.id(), BufReader::new(image))
                .map_err(Error::Tablet)?;
        }
        file_io::sync_directory(&tablet_path).map_err(Error::DirectorySync)?;

        let wal_path = directory.join("wal");
        fs::create_dir(&wal_path)?;
        let stream = Stream::create_with_segment_size(
            &wal_path,
            self.wal_base,
            self.wal_base.prev_scn,
            self.stream.segment_size(),
        )
        .map_err(Error::Wal)?;
        stream.set_local_append_enabled(false).map_err(Error::Wal)?;
        copy_wal(self.stream, &stream, self.wal_base, self.position)?;
        replay(&tablets, &stream, Some(self.image.bytes()))?;
        stream.close().map_err(Error::Wal)?;
        drop(tablets);

        let mut checkpoint = File::create_new(directory.join(CHECKPOINT))?;
        checkpoint.write_all(self.image.bytes())?;
        file_io::order_file_writes(&checkpoint)?;
        file_io::close_file(checkpoint)?;
        file_io::order_file_writes(&File::create_new(directory.join(STANDBY_ROLE))?)?;
        file_io::sync_directory(directory).map_err(Error::DirectorySync)?;
        rustix::fs::renameat_with(
            rustix::fs::CWD,
            directory,
            rustix::fs::CWD,
            parent.join(name),
            rustix::fs::RenameFlags::NOREPLACE,
        )
        .map_err(io::Error::from)?;
        let _published = stage.keep();
        file_io::sync_directory(&parent).map_err(Error::DirectorySync)?;
        Ok(())
    }

    /// Copy one fixed, applied WAL prefix. A retry resumes at the receiver's durable tail.
    pub fn catch_up(&self, standby: &mut Standby) -> Result<BaseInfo, Error> {
        let start = standby.position()?;
        let end = self.stream.applied_tail().map_err(Error::Wal)?;
        if start.curr_lsn < self.position.curr_lsn {
            return Err(Error::ReplicationPosition);
        }
        copy_wal(self.stream, &standby.stream, start, end)?;
        Ok(end)
    }
}

fn copy_wal(source: &Stream, target: &Stream, start: BaseInfo, end: BaseInfo) -> Result<(), Error> {
    if source.segment_size() != target.segment_size()
        || start.curr_lsn > end.curr_lsn
        || source.base_info(start.curr_lsn).map_err(Error::Wal)? != start
    {
        return Err(Error::ReplicationPosition);
    }
    let mut cursor = source.groups(start.curr_lsn);
    let mut position = start.curr_lsn;
    while position < end.curr_lsn {
        let Some(record) = cursor.read().map_err(Error::Wal)? else {
            return Err(Error::ReplicationPosition);
        };
        if record.end_lsn > end.curr_lsn {
            return Err(Error::ReplicationPosition);
        }
        position = target
            .append_imported(&[record.group])
            .map_err(Error::Wal)?
            .end_lsn;
    }
    if target.applied_tail().map_err(Error::Wal)? != end {
        return Err(Error::ReplicationPosition);
    }
    Ok(())
}

impl Standby {
    pub fn open(
        directory: &Path,
        layout: TableLayout,
        open_metadata: impl FnOnce(&Path, bool) -> Result<storage_metadata::Store, Error>,
    ) -> Result<Self, Error> {
        let directory = directory.canonicalize()?;
        let lock = lock_instance(&directory)?;
        if !directory.join(STANDBY_ROLE).try_exists()? {
            return Err(Error::StandbyRole);
        }
        let stream = Stream::open(directory.join("wal")).map_err(Error::Wal)?;
        stream.set_local_append_enabled(false).map_err(Error::Wal)?;
        let metadata = open_metadata(&directory.join("tablet"), false)?;
        Ok(Self {
            metadata,
            layout,
            directory,
            stream,
            _lock: lock,
        })
    }

    pub fn position(&self) -> Result<BaseInfo, Error> {
        self.stream.applied_tail().map_err(Error::Wal)
    }

    /// Replay the durable WAL and validate physical coverage at the receiver.
    pub fn verify(&mut self) -> Result<BaseInfo, Error> {
        let image = fs::read(self.directory.join(CHECKPOINT))?;
        let tablets = TabletStore::open_with_layout(
            &self.directory.join("tablet"), self.metadata.clone(), self.layout,
            file_io::DirectoryDurability::Required, &mut Default::default(),
        ).map_err(Error::Tablet)?;
        replay(&tablets, &self.stream, Some(&image))?;
        self.position()
    }

    /// Catch up from a stopped local primary without changing either node's role.
    pub fn catch_up_from(&mut self, primary: &Path) -> Result<BaseInfo, Error> {
        let primary = primary.canonicalize()?;
        let _primary_lock = lock_instance(&primary)?;
        if primary.join(STANDBY_ROLE).try_exists()? {
            return Err(Error::StandbyRole);
        }
        if primary.join(DEMOTED_ROLE).try_exists()? {
            return Err(Error::DemotedRole);
        }
        self.catch_up_with(&primary)
    }

    /// Switch to this standby after the old primary has stopped. Both data
    /// directories must be accessible to this process.
    pub fn switchover(mut self, old_primary: &Path) -> Result<BaseInfo, Error> {
        let old_primary = old_primary.canonicalize()?;
        let _primary_lock = lock_instance(&old_primary)?;
        if old_primary.join(STANDBY_ROLE).try_exists()? {
            return Err(Error::StandbyRole);
        }
        let marker = old_primary.join(DEMOTED_ROLE);
        let target = self.directory.metadata()?;
        let target_identity = format!("{:016x}:{:016x}\n", target.dev(), target.ino());
        let previous_attempt = match fs::read(&marker) {
            Ok(identity) if identity == target_identity.as_bytes() => true,
            Ok(_) => return Err(Error::DemotedRole),
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };

        let tip = self.catch_up_with(&old_primary)?;
        if !previous_attempt {
            let mut staged = tempfile::NamedTempFile::new_in(&old_primary)?;
            staged.write_all(target_identity.as_bytes())?;
            file_io::order_file_writes(staged.as_file())?;
            staged
                .persist_noclobber(&marker)
                .map_err(|error| error.error)?;
        }
        // Record demotion durably before allowing normal startup on the target.
        // If interrupted between the two writes, only this target may retry.
        file_io::sync_directory(&old_primary).map_err(Error::DirectorySync)?;
        fs::remove_file(self.directory.join(STANDBY_ROLE))?;
        file_io::sync_directory(&self.directory).map_err(Error::DirectorySync)?;
        Ok(tip)
    }

    fn catch_up_with(&mut self, primary: &Path) -> Result<BaseInfo, Error> {
        let source = Stream::open(primary.join("wal")).map_err(Error::Wal)?;
        source.set_local_append_enabled(false).map_err(Error::Wal)?;
        let tip = source.applied_tail().map_err(Error::Wal)?;
        copy_wal(&source, &self.stream, self.position()?, tip)?;
        if self.verify()? != tip {
            return Err(Error::ReplicationPosition);
        }
        Ok(tip)
    }
}

impl Drop for Standby {
    fn drop(&mut self) {
        let _ = self.stream.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use transaction::{Isolation, Mutation};

    fn file_metadata(path: &Path, create: bool) -> Result<storage_metadata::Store, Error> {
        Ok(if create {
            storage_metadata::Store::open(path)?
        } else {
            storage_metadata::Store::open_existing(path)?
        })
    }

    #[test]
    fn standby_replays_sequence_reservations_before_promotion() {
        use std::{num::NonZeroU64, time::{Duration, Instant}};

        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("primary");
        let destination = dir.path().join("standby");
        let primary = StorageEngine::open(&source).unwrap();
        let tablet = primary.allocate_test_tablet();
        let baseline = primary.capture_baseline().unwrap();
        baseline.seed(&destination, TableLayout::compact(), file_metadata).unwrap();
        let count = NonZeroU64::new(3).unwrap();
        let deadline = || Instant::now() + Duration::from_secs(10);
        assert_eq!(primary.tablets.reserve_sequence(&primary.engine, tablet, count, deadline()).unwrap(), 1..4);
        let mut standby = Standby::open(&destination, TableLayout::compact(), file_metadata).unwrap();
        baseline.catch_up(&mut standby).unwrap();
        standby.verify().unwrap();
        standby.verify().unwrap();
        drop(baseline);
        drop(primary);
        standby.switchover(&source).unwrap();
        let promoted = StorageEngine::open_existing(&destination).unwrap();
        assert_eq!(promoted.tablets.reserve_sequence(&promoted.engine, tablet, count, deadline()).unwrap(), 4..7);
    }

    #[test]
    fn seed_preserves_flushed_pending_rows_until_the_decision_arrives() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("primary");
        let target = dir.path().join("standby");
        let wal = source.join("wal");
        fs::create_dir_all(&wal).unwrap();
        drop(Stream::create_with_segment_size(&wal, BaseInfo::ORIGIN, 0, wal::SegmentSize::Small).unwrap());
        let tablet = {
            let primary = StorageEngine::open(&source).unwrap();
            let tablet = primary.allocate_test_tablet();
            let engine = primary.transaction_engine();
            let tx = engine.begin(Isolation::ReadCommitted, false).unwrap();
            let stmt = engine.begin_statement(&tx).unwrap();
            engine.write_statement_batch(&tx, &stmt, tablet,
                &[Mutation::put(b"key", &vec![7; 128 * 1024])]).unwrap();
            engine.end_statement(&tx, &stmt, false).unwrap();
            primary.checkpoint().unwrap();
            let baseline = primary.capture_baseline().unwrap();
            baseline.seed(&target, TableLayout::compact(), file_metadata).unwrap();
            let mut standby = Standby::open(&target, TableLayout::compact(), file_metadata).unwrap();
            assert_eq!(standby.stream.segment_size(), wal::SegmentSize::Small);
            standby.verify().unwrap();
            engine.commit(&tx).unwrap();
            baseline.catch_up(&mut standby).unwrap();
            standby.verify().unwrap();
            tablet
        };
        Standby::open(&target, TableLayout::compact(), file_metadata).unwrap().switchover(&source).unwrap();
        let promoted = StorageEngine::open_existing(&target).unwrap();
        let snapshot = promoted.transaction_engine().snapshot(None).unwrap();
        let reader = promoted.tablets().pin_read(tablet, &snapshot).unwrap();
        let rows = reader.get_many(&[b"key"]).unwrap();
        assert_eq!(rows[0].as_ref().unwrap().value.as_ref(), vec![7; 128 * 1024]);
    }
}
