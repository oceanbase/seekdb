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

mod catalog;
mod maintenance;
mod replication;

pub use catalog::{Index, Table, TableName, DEFAULT_DATABASE};
pub use maintenance::{Maintenance, MaintenanceReport};
pub use replication::{Baseline, Standby};

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use file_io::ExclusiveFile;
use tablet_storage::TabletStore;
use transaction::{Engine, Recovery};
use wal::{BaseInfo, Env, Next, Stream};

const CHECKPOINT: &str = "transaction.checkpoint";

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    DirectorySync(file_io::DirectorySyncError),
    Wal(wal::Error),
    Transaction(transaction::Error),
    Tablet(tablet_storage::Error),
    TabletWalMismatch(transaction::TabletPublication),
    MissingWal,
    StandbyRole,
    DemotedRole,
    ReplicationPosition,
    InvalidCatalog,
    DatabaseExists,
    DatabaseNotFound,
    TableExists,
    IndexExists,
    IndexNotFound,
    TableNotFound,
    CommitUnknown(Box<Error>),
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub struct Instance {
    engine: Arc<Engine>,
    ddl: Mutex<()>,
    tablets: TabletStore,
    stream: Stream,
    wal: Env,
    directory: PathBuf,
    // The mutex also serializes checkpoint publication with physical reclamation.
    checkpoint: Mutex<u64>,
    _lock: ExclusiveFile,
}

impl Instance {
    pub fn open(directory: &Path) -> Result<Self, Error> {
        fs::create_dir_all(directory)?;
        Self::open_directory(directory, true)
    }

    pub fn open_existing(directory: &Path) -> Result<Self, Error> {
        Self::open_directory(directory, false)
    }

    fn open_directory(directory: &Path, initialize: bool) -> Result<Self, Error> {
        let directory = directory.canonicalize()?;
        let lock = lock_instance(&directory)?;
        if directory.join(replication::STANDBY_ROLE).try_exists()? {
            return Err(Error::StandbyRole);
        }
        if directory.join(replication::DEMOTED_ROLE).try_exists()? {
            return Err(Error::DemotedRole);
        }
        let checkpoint = match fs::read(directory.join(CHECKPOINT)) {
            Ok(image) => Some(image),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        let wal_path = directory.join("wal");
        let wal_has_files = match fs::read_dir(&wal_path) {
            Ok(mut entries) => entries.next().transpose()?.is_some(),
            Err(error) if error.kind() == io::ErrorKind::NotFound && initialize => false,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Err(Error::MissingWal),
            Err(error) => return Err(error.into()),
        };
        let tablet_path = directory.join("tablet");
        let tablets = if !initialize || checkpoint.is_some() || wal_has_files {
            TabletStore::open_existing(tablet_path)
        } else {
            TabletStore::open(tablet_path)
        }
        .map_err(Error::Tablet)?;
        let can_bootstrap_wal =
            initialize && checkpoint.is_none() && tablets.is_empty().map_err(Error::Tablet)?;
        if can_bootstrap_wal {
            fs::create_dir_all(&wal_path)?;
        } else if !wal_path.try_exists()? {
            return Err(Error::MissingWal);
        }
        let wal = Env::new(
            wal_path
                .to_str()
                .ok_or(io::ErrorKind::InvalidInput)
                .map_err(io::Error::from)?,
            0,
        );
        file_io::sync_directory(&directory).map_err(Error::DirectorySync)?;
        if let Some(parent) = directory.parent() {
            file_io::sync_directory(parent).map_err(Error::DirectorySync)?;
        }
        wal.start().map_err(Error::Wal)?;
        let stream = match wal.open() {
            Ok(stream) => stream,
            Err(wal::Error::NotFound) => {
                if !can_bootstrap_wal {
                    return Err(Error::MissingWal);
                }
                let base = BaseInfo {
                    curr_lsn: 0,
                    prev_lsn: 0,
                    prev_scn: 0,
                    prev_log_id: 0,
                    prev_accumulated_checksum: 0,
                };
                wal.create(base, 0).map_err(Error::Wal)?
            }
            Err(error) => return Err(Error::Wal(error)),
        };
        match tablets.pin(catalog::TABLET) {
            Ok(_) => {}
            Err(tablet_storage::Error::UnregisteredTablet(_))
                if initialize
                    && checkpoint.is_none()
                    && stream.progress().map_err(Error::Wal)?.end_lsn == 0
                    && tablets.is_empty().map_err(Error::Tablet)? =>
            {
                tablets.register(catalog::TABLET).map_err(Error::Tablet)?;
            }
            Err(error) => return Err(Error::Tablet(error)),
        }
        validate_tablet_wal(&tablets, &stream)?;
        let recovery = replay(&tablets, &stream, checkpoint.as_deref())?;
        let checkpoint_scn = recovery.checkpoint_scn();
        let engine = recovery.promote().map_err(Error::Transaction)?;
        catalog::validate_live_roots(&engine, &tablets)?;
        Ok(Self {
            engine: Arc::new(engine),
            ddl: Mutex::new(()),
            tablets,
            stream,
            wal,
            directory,
            checkpoint: Mutex::new(checkpoint_scn),
            _lock: lock,
        })
    }

    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    pub fn tablets(&self) -> &TabletStore {
        &self.tablets
    }

    /// Select a durable transaction checkpoint before advancing WAL retention.
    /// Physical tablet deletion must share this serialization boundary.
    pub fn checkpoint(&self) -> Result<u64, Error> {
        let mut selected_scn = self
            .checkpoint
            .lock()
            .map_err(|_| io::Error::other("checkpoint lock poisoned"))?;
        let base = self.stream.applied_segment_boundary().map_err(Error::Wal)?;
        let image = self.engine.checkpoint().map_err(Error::Transaction)?;
        self.tablets.prepare_checkpoint(&image).map_err(Error::Tablet)?;
        let pending = self.directory.join("transaction.checkpoint.pending");
        let mut file = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&pending)?;
        file.write_all(image.bytes())?;
        file_io::order_file_writes(&file)?;
        file_io::close_file(file)?;
        fs::rename(pending, self.directory.join(CHECKPOINT))?;
        file_io::sync_directory(&self.directory).map_err(Error::DirectorySync)?;
        self.engine
            .acknowledge_checkpoint(&image)
            .map_err(Error::Transaction)?;
        *selected_scn = image.replay_scn();
        self.stream
            .set_base_lsn(base.curr_lsn)
            .map(|progress| progress.base_lsn)
            .map_err(Error::Wal)
    }
}

fn lock_instance(directory: &Path) -> io::Result<ExclusiveFile> {
    ExclusiveFile::try_new(
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join("instance.lock"))?,
    )
}

impl Drop for Instance {
    fn drop(&mut self) {
        self.engine.retire();
        self.wal.stop();
    }
}

fn validate_tablet_wal(tablets: &TabletStore, stream: &Stream) -> Result<(), Error> {
    let wal = stream.progress().map_err(Error::Wal)?;
    let base = stream.base_info(wal.base_lsn).map_err(Error::Wal)?;
    for tablet in tablets.pin_all().map_err(Error::Tablet)? {
        let Some(root) = tablet.coverage() else {
            continue;
        };
        if root.replay_lsn > wal.end_lsn || root.through > wal.end_scn {
            return Err(Error::TabletWalMismatch(root));
        }
        // WAL before the retained base is covered by the recovery checkpoint.
        // A retained publication position can still be checked against its SCN.
        let matches_wal = if root.replay_lsn < wal.base_lsn {
            root.through <= base.prev_scn
        } else {
            stream
                .replay_boundary(root.replay_lsn)
                .map_err(Error::Wal)?
                .is_some_and(|position| position.prev_scn == root.through)
        };
        if !matches_wal {
            return Err(Error::TabletWalMismatch(root));
        }
    }
    Ok(())
}

fn replay(tablets: &TabletStore, stream: &Stream, image: Option<&[u8]>) -> Result<Recovery, Error> {
    let mut recovery = Recovery::open(stream.clone(), image).map_err(Error::Transaction)?;
    tablets
        .validate_recovery(&mut recovery)
        .map_err(Error::Tablet)?;
    recovery.enable_history_retention();
    let start = recovery.checkpoint_lsn();
    let tail = stream.progress().map_err(Error::Wal)?;
    let mut cursor = stream.cursor(start, false);
    loop {
        match cursor.next(tail.end_scn).map_err(Error::Wal)? {
            Next::Entry if cursor.end_lsn() <= tail.end_lsn => {
                match recovery.apply_record(cursor.lsn(), cursor.scn(), cursor.payload()) {
                    Ok(()) => {}
                    Err(transaction::Error::EffectsPending) => {
                        let pending = recovery
                            .pending_effect_commit()
                            .ok_or(Error::Transaction(transaction::Error::InvalidLog))?;
                        catalog::install(tablets, &pending.effects)?;
                        recovery
                            .acknowledge_effect_commit(cursor.lsn())
                            .map_err(Error::Transaction)?;
                    }
                    Err(error) => return Err(Error::Transaction(error)),
                }
            }
            Next::End => break,
            _ => return Err(Error::Transaction(transaction::Error::InvalidLog)),
        }
    }
    recovery.seal(tail.end_lsn).map_err(Error::Transaction)?;
    Ok(recovery)
}
