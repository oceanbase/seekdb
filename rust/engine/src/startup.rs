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

use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use file_io::{DirectoryDurability, DirectorySyncSummary, ExclusiveFile};
use crate::kv::Store;
use crate::tablet::{TableLayout, TabletStore};
use transaction::{EffectCommitError, Recovery};
use wal::{BaseInfo, Env, RecoveryLog, SegmentSize, Stream};

use crate::{Error, StorageEngine, checkpoint::CheckpointStore, tablet_lifecycle};

/// Holds the instance lock while the caller opens the selected metadata backend.
pub struct StorageDirectory {
    path: PathBuf,
    lock: ExclusiveFile,
    allow_create: bool,
    create_metadata: bool,
}

impl StorageDirectory {
    pub fn open(directory: &Path, allow_create: bool) -> Result<Self, Error> {
        if allow_create {
            fs::create_dir_all(directory)?;
        }
        let directory = directory.canonicalize()?;
        let lock = lock_instance(&directory)?;
        let wal_path = directory.join("wal");
        if !allow_create && !wal_path.try_exists()? {
            return Err(Error::MissingWal);
        }
        let bootstrap_metadata =
            allow_create && Stream::is_pristine_bootstrap(&wal_path).map_err(Error::wal)?;
        Ok(Self { path: directory, lock, allow_create, create_metadata: bootstrap_metadata })
    }

    pub fn metadata_path(&self) -> PathBuf {
        self.path.join("tablet")
    }

    pub fn can_create_metadata(&self) -> bool {
        self.create_metadata
    }
}

impl StorageEngine {
    pub fn open_directory(directory: StorageDirectory, metadata: Store) -> Result<Self, Error> {
        let layout = TableLayout::default().with_root(crate::METADATA_TABLET, None);
        Self::open_with_layout(directory, metadata, layout, SegmentSize::Standard)
    }

    /// Compact stores keep their data in the root tablet and grow files on demand.
    pub fn open_compact(
        directory: StorageDirectory,
        metadata: Store,
        root: &'static storage_row::Layout,
    ) -> Result<Self, Error> {
        let layout = TableLayout::compact().with_root(crate::METADATA_TABLET, Some(root));
        Self::open_with_layout(directory, metadata, layout, SegmentSize::Small)
    }

    fn open_with_layout(
        directory: StorageDirectory,
        metadata: Store,
        layout: TableLayout,
        wal_segment_size: SegmentSize,
    ) -> Result<Self, Error> {
        let durability = DirectoryDurability::Required;
        let summary = &mut DirectorySyncSummary::default();
        let tablet_path = directory.metadata_path();
        let StorageDirectory { path: directory, lock, allow_create, .. } = directory;
        let wal_path = directory.join("wal");
        let tablets = TabletStore::open_with_layout(
            &tablet_path, metadata, layout, durability, summary,
        ).map_err(Error::Tablet)?;
        let checkpoint = tablets.recovery_directory().map_err(Error::Tablet)?;
        let can_bootstrap_wal = allow_create && tablets.is_empty().map_err(Error::Tablet)?;
        if can_bootstrap_wal {
            fs::create_dir_all(&wal_path)?;
        } else if !wal_path.try_exists()? {
            return Err(Error::MissingWal);
        }
        let wal = Env::new(wal_path, 0);
        durability.sync_directory(&directory, summary).map_err(Error::DirectorySync)?;
        if let Some(parent) = directory.parent() {
            durability.sync_directory(parent, summary).map_err(Error::DirectorySync)?;
        }
        wal.start().map_err(Error::wal)?;
        let stream = match wal.open() {
            Ok(stream) => stream,
            Err(wal::Error::NotFound) => {
                if !can_bootstrap_wal {
                    return Err(Error::MissingWal);
                }
                wal.create_with_segment_size(BaseInfo::ORIGIN, 0, wal_segment_size).map_err(Error::wal)?
            }
            Err(error) => return Err(Error::wal(error)),
        };
        match tablets.check_root(tablet_lifecycle::METADATA_TABLET) {
            Ok(_) => {}
            Err(crate::tablet::Error::UnregisteredTablet(_))
                if allow_create
                    && stream.recovery_bounds().map_err(Error::wal)?.durable_end_lsn == 0
                    && tablets.is_empty().map_err(Error::Tablet)? =>
            {
                tablets.register(tablet_lifecycle::METADATA_TABLET).map_err(Error::Tablet)?;
            }
            Err(error) => return Err(Error::Tablet(error)),
        }
        let recovery = replay(&tablets, &stream, checkpoint)?;
        let checkpoint_scn = recovery.checkpoint_scn();
        let engine = recovery.promote().map_err(Error::transaction)?;
        Ok(Self {
            engine: Arc::new(engine),
            tablet_lifecycle: Mutex::new(()),
            maintenance: Mutex::new(Default::default()),
            tablets,
            stream,
            wal,
            checkpoint: CheckpointStore::new(checkpoint_scn),
            _lock: lock,
        })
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

// Keep the WAL reader's error conversion local to recovery.
struct ReplayError(Error);

impl From<wal::Error> for ReplayError {
    fn from(error: wal::Error) -> Self {
        Self(Error::wal(error))
    }
}

fn replay(
    tablets: &TabletStore,
    stream: &Stream,
    directory: Option<transaction::CheckpointDirectory>,
) -> Result<Recovery, Error> {
    let log = RecoveryLog::open(stream).map_err(Error::wal)?;
    let mut recovery = Recovery::open_paged(stream.clone(), directory, tablets.checkpoint_source())
        .map_err(Error::transaction)?;
    let coverage = tablets.recovery_coverage(recovery.required_wal_lsn()).map_err(Error::Tablet)?;
    let publications = coverage.iter().map(|&root| (root.replay_lsn, root.through, root));
    if let Some(root) = log.mismatched_publication(publications).map_err(Error::wal)? {
        return Err(Error::TabletWalMismatch { tablet: root.tablet, from_exclusive: root.from_exclusive, through: root.through, replay_lsn: root.replay_lsn });
    }
    recovery
        .validate_physical_coverage(&coverage)
        .map_err(|error| Error::Tablet(crate::tablet::Error::transaction(error)))?;
    recovery.enable_history_retention();
    let end = log.replay_from(recovery.required_wal_lsn(), |entry| {
        recovery.apply_record_with_effects(entry.lsn, entry.scn, entry.payload, |pending| {
            tablet_lifecycle::install_effects(
                tablets, &pending.effects, pending.version, pending.lsn,
                |tablet, lower, through| pending.stream_source_rows(tablet, lower, through),
            )
        }).map_err(|error| ReplayError(match error {
            EffectCommitError::Install(error) => error,
            EffectCommitError::Transaction(error) => Error::transaction(error),
        }))
    }).map_err(|err| err.0)?;
    tablets.bind_pending_transactions(recovery.reader()).map_err(Error::Tablet)?;
    recovery.seal(end).map_err(Error::transaction)?;
    tablets.validate_live_tablets(&recovery).map_err(Error::Tablet)?;
    Ok(recovery)
}
