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

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use file_io::{DirectoryDurability, DirectorySyncSummary};
use crate::kv::Store;
use crate::tablet::{TableLayout, TabletStore};
use transaction::{EffectCommitError, Recovery};
use wal::{BaseInfo, Env, RecoveryLog, Stream};

use crate::{Error, StorageEngine, TabletId, TabletRead, checkpoint::CheckpointStore, tablet_lifecycle};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SegmentSize {
    Standard,
    Small,
}

pub struct StorageOptions {
    pub wal_segment_size: SegmentSize,
    pub table_layout: TableLayout,
    pub directory_durability: DirectoryDurability,
}

/// Inspect the WAL before deciding whether the caller may create metadata.
pub struct StorageDirectory {
    pub(super) path: PathBuf,
    allow_create: bool,
    create_metadata: bool,
}

impl StorageDirectory {
    pub fn open(directory: &Path, allow_create: bool) -> Result<Self, Error> {
        if allow_create {
            fs::create_dir_all(directory)?;
        }
        let directory = directory.canonicalize()?;
        let wal_path = directory.join("wal");
        if !allow_create && !wal_path.try_exists()? {
            return Err(Error::MissingWal);
        }
        let bootstrap_metadata =
            allow_create && Stream::is_pristine_bootstrap(&wal_path).map_err(Error::wal)?;
        Ok(Self { path: directory, allow_create, create_metadata: bootstrap_metadata })
    }

    pub fn can_create_metadata(&self) -> bool {
        self.create_metadata
    }
}

impl StorageEngine {
    pub fn open_rows(
        directory: StorageDirectory,
        metadata: crate::kv::Store,
    ) -> Result<Self, Error> {
        let options = StorageOptions {
            wal_segment_size: SegmentSize::Standard,
            table_layout: crate::TableLayout::default().with_root(crate::METADATA_TABLET, None),
            directory_durability: DirectoryDurability::Required,
        };
        StorageEngine::open_directory(directory, options, metadata, &mut Default::default())
    }

    pub fn open_directory(
        directory: StorageDirectory,
        options: StorageOptions,
        metadata: Store,
        summary: &mut DirectorySyncSummary,
    ) -> Result<Self, Error> {
        directory.recover(options, metadata, summary)?.into_writable()
    }
}

/// A verified local recovery cut. It owns the storage until the caller either
/// drops it or transfers it to the writable engine. No writer threads run yet.
pub struct RecoveredStore {
    recovery: Recovery,
    tablets: TabletStore,
    stream: Stream,
    wal: Env,
}

impl StorageDirectory {
    /// Open and replay local storage while keeping foreground WAL appends closed.
    pub fn recover(
        self,
        options: StorageOptions,
        metadata: Store,
        summary: &mut DirectorySyncSummary,
    ) -> Result<RecoveredStore, Error> {
        let durability = options.directory_durability;
        let StorageDirectory { path: directory, allow_create, .. } = self;
        let wal_path = directory.join("wal");
        let _recovery = tracing::error_span!("recovery", path = %directory.display()).entered();
        tracing::info!("opening storage");
        let tablets = TabletStore::open_with_layout(
            &directory, metadata, options.table_layout, durability, summary,
        ).map_err(Error::Tablet)?;
        let checkpoint = tablets.recovery_directory().map_err(Error::Tablet)?;
        let can_bootstrap_wal = allow_create && tablets.is_empty().map_err(Error::Tablet)?;
        if can_bootstrap_wal {
            fs::create_dir_all(&wal_path)?;
            Stream::discard_incomplete_creation(&wal_path).map_err(Error::wal)?;
        } else if !wal_path.try_exists()? {
            return Err(Error::MissingWal);
        }
        let wal = Env::new(wal_path, 0);
        file_io::sync_directory_with(durability, &directory, summary).map_err(Error::DirectorySync)?;
        if let Some(parent) = directory.parent() {
            file_io::sync_directory_with(durability, parent, summary).map_err(Error::DirectorySync)?;
        }
        wal.start().map_err(Error::wal)?;
        let stream = match wal.open() {
            Ok(stream) => stream,
            Err(wal::Error::NotFound) => {
                if !can_bootstrap_wal {
                    return Err(Error::MissingWal);
                }
                let size = match options.wal_segment_size {
                    SegmentSize::Standard => wal::SegmentSize::Standard,
                    SegmentSize::Small => wal::SegmentSize::Small,
                };
                wal.create_with_segment_size(BaseInfo::ORIGIN, 0, size).map_err(Error::wal)?
            }
            Err(error) => return Err(Error::wal(error)),
        };
        stream.set_local_append_enabled(false).map_err(Error::wal)?;
        match tablets.check_root(crate::METADATA_TABLET) {
            Ok(_) => {}
            Err(crate::tablet::Error::UnregisteredTablet(_))
                if allow_create
                    && stream.recovery_bounds().map_err(Error::wal)?.durable_end_lsn == 0
                    && tablets.is_empty().map_err(Error::Tablet)? =>
            {
                tablets.register(crate::METADATA_TABLET).map_err(Error::Tablet)?;
            }
            Err(error) => return Err(Error::Tablet(error)),
        }
        let recovery = replay(&tablets, &stream, checkpoint)?;
        Ok(RecoveredStore { recovery, tablets, stream, wal })
    }
}

impl RecoveredStore {
    /// Pin a tablet at the sealed version, including rows recovered from WAL.
    pub fn read(&self, tablet: TabletId) -> Result<TabletRead, Error> {
        let snapshot = self.recovery.sealed_snapshot().map_err(Error::transaction)?;
        self.tablets.pin_read(tablet, &snapshot).map_err(Error::Tablet)
    }

    pub fn into_follower(self) -> Result<StorageEngine, Error> {
        let Self { recovery, tablets, stream, wal } = self;
        let checkpoint = CheckpointStore::new(recovery.checkpoint_scn());
        let (recovery, engine) = recovery.follow().map_err(Error::transaction)?;
        Ok(StorageEngine {
            engine: Arc::new(engine),
            follower: Some(Box::new(Mutex::new(recovery))),
            maintenance: Mutex::new(Default::default()),
            tablets: Arc::new(tablets), stream, wal, checkpoint,
        })
    }

    /// Consume the recovered state exactly once, retaining any pinned views.
    pub fn into_writable(self) -> Result<StorageEngine, Error> {
        let Self { recovery, tablets, stream, wal } = self;
        let checkpoint_scn = recovery.checkpoint_scn();
        stream.set_local_append_enabled(true).map_err(Error::wal)?;
        let engine = recovery.promote().map_err(Error::transaction)?;
        engine.set_resident_pressure(std::num::NonZeroUsize::new(crate::maintenance::RESIDENT_PRESSURE).unwrap());
        tracing::info!(checkpoint_scn, "storage recovery complete");
        Ok(StorageEngine {
            follower: None,
            engine: Arc::new(engine),
            maintenance: Mutex::new(Default::default()),
            tablets: Arc::new(tablets),
            stream,
            wal,
            checkpoint: CheckpointStore::new(checkpoint_scn),
        })
    }
}

fn replay(
    tablets: &TabletStore,
    stream: &Stream,
    directory: Option<transaction::CheckpointDirectory>,
) -> Result<Recovery, Error> {
    let log = RecoveryLog::open(stream).map_err(Error::wal)?;
    let mut recovery = Recovery::open_paged(
        stream.clone(), directory, tablets.checkpoint_source(), tablets.memory.clone(), crate::METADATA_TABLET,
    )
        .map_err(Error::transaction)?;
    tablets.restore_topology(&recovery).map_err(Error::Tablet)?;
    let coverage = tablets.recovery_coverage(recovery.required_wal_lsn()).map_err(Error::Tablet)?;
    let publications = coverage.iter().map(|&root| (root.replay_lsn, root.through, root));
    if let Some(root) = log.mismatched_publication(publications).map_err(Error::wal)? {
        return Err(Error::TabletWalMismatch(crate::TabletPublication {
            tablet: root.tablet, from_exclusive: root.from_exclusive, through: root.through, replay_lsn: root.replay_lsn,
        }));
    }
    recovery
        .validate_physical_coverage(&coverage)
        .map_err(|error| Error::Tablet(crate::tablet::Error::transaction(error)))?;
    recovery.enable_history_retention();
    apply_log(tablets, &mut recovery)?;
    recovery.seal().map_err(Error::transaction)?;
    Ok(recovery)
}

pub(super) fn apply_log(tablets: &TabletStore, recovery: &mut Recovery) -> Result<(), Error> {
    recovery.replay(|pending| {
        tablet_lifecycle::install_effects(
            tablets, &pending.effects, pending.version, pending.lsn,
            |tablet, lower, through| pending.stream_source_rows(tablet, lower, through),
        )
    }).map_err(|error| match error {
        EffectCommitError::Install(error) => error,
        EffectCommitError::Transaction(transaction::Error::Wal(error)) => Error::wal(error),
        EffectCommitError::Transaction(error) => Error::transaction(error),
    })?;
    tablets.bind_pending_transactions(recovery.reader()).map_err(Error::Tablet)?;
    tablets.validate_live_tablets(recovery).map_err(Error::Tablet)
}
