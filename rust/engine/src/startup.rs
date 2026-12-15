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
use wal::{BaseInfo, Env, RecoveryLog, SegmentSize, Stream};

use crate::{Error, StorageEngine, checkpoint::CheckpointStore, tablet_lifecycle};

pub struct StorageOptions {
    pub wal_segment_size: SegmentSize,
    pub table_layout: TableLayout,
    pub directory_durability: DirectoryDurability,
}

/// Inspect the WAL before deciding whether the caller may create metadata.
pub struct StorageDirectory {
    path: PathBuf,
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
            allow_create && Stream::is_pristine_bootstrap(&wal_path).map_err(Error::Wal)?;
        Ok(Self { path: directory, allow_create, create_metadata: bootstrap_metadata })
    }

    pub fn can_create_metadata(&self) -> bool {
        self.create_metadata
    }
}

impl StorageEngine {
    pub fn open_directory(
        directory: StorageDirectory,
        options: StorageOptions,
        metadata: Store,
        summary: &mut DirectorySyncSummary,
    ) -> Result<Self, Error> {
        let durability = options.directory_durability;
        let StorageDirectory { path: directory, allow_create, .. } = directory;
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
            Stream::discard_incomplete_creation(&wal_path).map_err(Error::Wal)?;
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
                wal.create_with_segment_size(BaseInfo::ORIGIN, 0, options.wal_segment_size).map_err(Error::Wal)?
            }
            Err(error) => return Err(Error::Wal(error)),
        };
        match tablets.check_root(tablet_lifecycle::METADATA_TABLET) {
            Ok(_) => {}
            Err(crate::tablet::Error::UnregisteredTablet(_))
                if allow_create
                    && stream.recovery_bounds().map_err(Error::Wal)?.durable_end_lsn == 0
                    && tablets.is_empty().map_err(Error::Tablet)? =>
            {
                tablets.register(tablet_lifecycle::METADATA_TABLET).map_err(Error::Tablet)?;
            }
            Err(error) => return Err(Error::Tablet(error)),
        }
        let recovery = replay(&tablets, &stream, checkpoint)?;
        let checkpoint_scn = recovery.checkpoint_scn();
        let engine = recovery.promote().map_err(Error::Transaction)?;
        tracing::info!(checkpoint_scn, "storage recovery complete");
        Ok(Self {
            engine: Arc::new(engine),
            maintenance: Mutex::new(Default::default()),
            tablets,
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
    let log = RecoveryLog::open(stream)?;
    let mut recovery = Recovery::open_paged(stream.clone(), directory, tablets.checkpoint_source())
        .map_err(Error::Transaction)?;
    let coverage = tablets.recovery_coverage(recovery.required_wal_lsn()).map_err(Error::Tablet)?;
    let publications = coverage.iter().map(|&root| (root.replay_lsn, root.through, root));
    if let Some(root) = log.mismatched_publication(publications)? {
        return Err(Error::TabletWalMismatch(root));
    }
    recovery
        .validate_physical_coverage(&coverage)
        .map_err(|error| Error::Tablet(crate::tablet::Error::Transaction(error)))?;
    recovery.enable_history_retention();
    let end = log.replay_from(recovery.required_wal_lsn(), |entry| {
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
    tablets.validate_live_tablets(&recovery).map_err(Error::Tablet)?;
    Ok(recovery)
}
