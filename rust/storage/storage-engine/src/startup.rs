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
use std::path::Path;
use std::sync::{Arc, Mutex};

use file_io::{DirectoryDurability, DirectorySyncSummary, ExclusiveFile};
use storage_metadata::Store;
use tablet_storage::{TableLayout, TabletStore};
use transaction::{EffectCommitError, Recovery};
use wal::{BaseInfo, Env, RecoveryLog, SegmentSize, Stream};

use crate::{Error, StorageEngine, checkpoint::CheckpointStore, tablet_lifecycle};

struct InstanceSizing {
    segment: SegmentSize,
    tables: TableLayout,
}

impl InstanceSizing {
    fn standard() -> Self {
        Self { segment: SegmentSize::Standard, tables: TableLayout::default() }
    }

    fn compact() -> Self {
        Self { segment: SegmentSize::Small, tables: TableLayout::compact() }
    }
}

impl StorageEngine {
    /// Open an instance using terminal, file-backed metadata.
    pub fn open_file(
        directory: &Path,
        allow_create: bool,
        durability: DirectoryDurability,
        summary: &mut DirectorySyncSummary,
    ) -> Result<Self, Error> {
        Self::open_directory(directory, allow_create, InstanceSizing::compact(), durability, summary,
            |path, create, summary| Ok(Store::open_with_durability(path, create, durability, summary)?))
    }

    /// The factory runs under the instance lock, after determining whether metadata may be created.
    pub fn open_with_metadata(
        directory: &Path,
        allow_create: bool,
        open_metadata: impl FnOnce(&Path, bool) -> Result<Store, Error>,
    ) -> Result<Self, Error> {
        Self::open_directory(directory, allow_create, InstanceSizing::standard(),
            DirectoryDurability::Required, &mut DirectorySyncSummary::default(),
            |path, create, _| open_metadata(path, create))
    }

    fn open_directory(
        directory: &Path,
        allow_create: bool,
        sizing: InstanceSizing,
        durability: DirectoryDurability,
        summary: &mut DirectorySyncSummary,
        open_metadata: impl FnOnce(&Path, bool, &mut DirectorySyncSummary) -> Result<Store, Error>,
    ) -> Result<Self, Error> {
        if allow_create {
            fs::create_dir_all(directory)?;
        }
        let directory = directory.canonicalize()?;
        let lock = lock_instance(&directory)?;
        if directory.join("standby.role").try_exists()? || directory.join("demoted.role").try_exists()? {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "replica data directory").into());
        }
        let wal_path = directory.join("wal");
        if !allow_create && !wal_path.try_exists()? {
            return Err(Error::MissingWal);
        }
        let bootstrap_metadata =
            allow_create && Stream::is_pristine_bootstrap(&wal_path).map_err(Error::Wal)?;
        let tablet_path = directory.join("tablet");
        let metadata = open_metadata(&tablet_path, bootstrap_metadata, summary)?;
        let tablets = TabletStore::open_with_layout(
            &tablet_path, metadata.clone(), sizing.tables, durability, summary,
        ).map_err(Error::Tablet)?;
        let checkpoint = CheckpointStore::recovery_image(&tablets)?;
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
        wal.start().map_err(Error::Wal)?;
        let stream = match wal.open() {
            Ok(stream) => stream,
            Err(wal::Error::NotFound) => {
                if !can_bootstrap_wal {
                    return Err(Error::MissingWal);
                }
                wal.create_with_segment_size(BaseInfo::ORIGIN, 0, sizing.segment).map_err(Error::Wal)?
            }
            Err(error) => return Err(Error::Wal(error)),
        };
        match tablets.pin(tablet_lifecycle::METADATA_TABLET) {
            Ok(_) => {}
            Err(tablet_storage::Error::UnregisteredTablet(_))
                if allow_create
                    && stream.recovery_bounds().map_err(Error::Wal)?.durable_end_lsn == 0
                    && tablets.is_empty().map_err(Error::Tablet)? =>
            {
                tablets.register(tablet_lifecycle::METADATA_TABLET).map_err(Error::Tablet)?;
            }
            Err(error) => return Err(Error::Tablet(error)),
        }
        let recovery = replay(&tablets, &stream, checkpoint.as_deref())?;
        let checkpoint_scn = recovery.checkpoint_scn();
        let engine = recovery.promote().map_err(Error::Transaction)?;
        Ok(Self {
            engine: Arc::new(engine),
            tablet_lifecycle: Mutex::new(()),
            maintenance: Mutex::new(Default::default()),
            tablets,
            metadata,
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

fn replay(
    tablets: &TabletStore,
    stream: &Stream,
    image: Option<&[u8]>,
) -> Result<Recovery, Error> {
    let log = RecoveryLog::open(stream)?;
    for tablet in tablets.pin_all().map_err(Error::Tablet)? {
        let Some(root) = tablet.coverage() else { continue };
        if !log.matches_publication(root.replay_lsn, root.through)? {
            return Err(Error::TabletWalMismatch(root));
        }
    }
    let mut recovery = Recovery::open(stream.clone(), image).map_err(Error::Transaction)?;
    let coverage = tablets
        .physical_coverage(&recovery.required_physical_tablets())
        .map_err(Error::Tablet)?;
    recovery
        .validate_physical_coverage(&coverage)
        .map_err(|error| Error::Tablet(tablet_storage::Error::Transaction(error)))?;
    recovery.enable_history_retention();
    let end = log.replay_from(recovery.checkpoint_lsn(), |entry| {
        recovery.apply_record_with_effects(entry.lsn, entry.scn, entry.payload, |pending| {
            tablet_lifecycle::install_effects(
                tablets, &pending.effects, pending.version, pending.lsn,
                |tablet, lower, through| pending.stream_source_rows(tablet, lower, through),
            )
        }).map_err(|error| match error {
            EffectCommitError::Install(error) => error,
            EffectCommitError::Transaction(error) => Error::Transaction(error),
        })
    })?;
    tablets.bind_pending_transactions(recovery.reader()).map_err(Error::Tablet)?;
    recovery.seal(end).map_err(Error::Transaction)?;
    for tablet in recovery.live_tablets() {
        tablets.pin(tablet).map_err(Error::Tablet)?;
    }
    Ok(recovery)
}

#[cfg(test)]
impl StorageEngine {
    pub(crate) fn open(directory: &Path) -> Result<Self, Error> {
        Self::open_with_metadata(directory, true, open_test_metadata)
    }

    pub(crate) fn open_existing(directory: &Path) -> Result<Self, Error> {
        Self::open_with_metadata(directory, false, open_test_metadata)
    }
}

#[cfg(test)]
fn open_test_metadata(path: &Path, create: bool) -> Result<Store, Error> {
    Ok(if create { Store::open(path)? } else { Store::open_existing(path)? })
}
