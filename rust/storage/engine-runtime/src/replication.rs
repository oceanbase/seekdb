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
use tablet_storage::{PhysicalTablet, TabletStore};
use transaction::Checkpoint;
use wal::{BaseInfo, ImportedGroup, Next, ReadRetention, Stream};

use crate::{lock_instance, Error, Instance, CHECKPOINT};

pub(crate) const STANDBY_ROLE: &str = "standby.role";
pub(crate) const DEMOTED_ROLE: &str = "demoted.role";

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
    stream: Stream,
    _lock: ExclusiveFile,
}

impl Instance {
    pub fn capture_baseline(&self) -> Result<Baseline<'_>, Error> {
        let _ddl = self.ddl.lock().map_err(|_| Error::InvalidCatalog)?;
        let _checkpoint = self
            .checkpoint
            .lock()
            .map_err(|_| io::Error::other("checkpoint lock poisoned"))?;
        // Keep history at the checkpoint available until the physical generation is pinned.
        let _history = self.engine.snapshot(None).map_err(Error::Transaction)?;
        let wal_base = self.stream.applied_segment_boundary().map_err(Error::Wal)?;
        let image = self.engine.checkpoint().map_err(Error::Transaction)?;
        let position = Checkpoint::inspect_position(image.bytes()).map_err(Error::Transaction)?;
        let retention = self
            .stream
            .retain_for_read(wal_base.curr_lsn)
            .map_err(Error::Wal)?;
        Ok(Baseline {
            image,
            position,
            wal_base,
            roots: self.tablets.pin_all().map_err(Error::Tablet)?,
            stream: &self.stream,
            _retention: retention,
        })
    }
}

impl Baseline<'_> {
    /// Seed a new directory. Publish the finished standby atomically, without replacing any node.
    pub fn seed(&self, destination: &Path) -> Result<(), Error> {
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
        let tablets = TabletStore::open(&tablet_path).map_err(Error::Tablet)?;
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
        let stream = Stream::create(path_str(&wal_path)?, self.wal_base, self.wal_base.prev_scn);
        stream.set_local_append_enabled(false).map_err(Error::Wal)?;
        copy_wal(self.stream, &stream, self.wal_base, self.position)?;
        crate::replay(&tablets, &stream, Some(self.image.bytes()))?;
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
    if start.curr_lsn > end.curr_lsn
        || source.base_info(start.curr_lsn).map_err(Error::Wal)? != start
    {
        return Err(Error::ReplicationPosition);
    }
    let mut cursor = source.cursor(start.curr_lsn, true);
    let mut position = start.curr_lsn;
    while position < end.curr_lsn {
        if cursor.next(end.prev_scn).map_err(Error::Wal)? != Next::Entry
            || cursor.end_lsn() > end.curr_lsn
        {
            return Err(Error::ReplicationPosition);
        }
        position = target
            .append_imported(&[ImportedGroup {
                source_lsn: cursor.lsn(),
                source_scn: cursor.scn(),
                zero_padding_before: cursor.zero_padding_before(),
                bytes: cursor.bytes(),
            }])
            .map_err(Error::Wal)?
            .end_lsn;
    }
    if target.applied_tail().map_err(Error::Wal)? != end {
        return Err(Error::ReplicationPosition);
    }
    Ok(())
}

impl Standby {
    pub fn open(directory: &Path) -> Result<Self, Error> {
        let directory = directory.canonicalize()?;
        let lock = lock_instance(&directory)?;
        if !directory.join(STANDBY_ROLE).try_exists()? {
            return Err(Error::StandbyRole);
        }
        let stream = Stream::open(path_str(&directory.join("wal"))?);
        stream.set_local_append_enabled(false).map_err(Error::Wal)?;
        stream.status().map_err(Error::Wal)?;
        Ok(Self {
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
        let tablets = TabletStore::open(self.directory.join("tablet")).map_err(Error::Tablet)?;
        crate::replay(&tablets, &self.stream, Some(&image))?;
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
        let source = Stream::open(path_str(&primary.join("wal"))?);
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

fn path_str(path: &Path) -> io::Result<&str> {
    path.to_str()
        .ok_or_else(|| io::ErrorKind::InvalidInput.into())
}
