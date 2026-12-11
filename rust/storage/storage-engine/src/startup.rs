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

use file_io::ExclusiveFile;
use tablet_storage::TabletStore;
use transaction::{EffectCommitError, Recovery};
use wal::{BaseInfo, Env, Next, Stream};

use crate::{Error, StorageEngine, checkpoint::CheckpointStore, replication, tablet_lifecycle};

enum OpenMode {
    CreateOrOpen,
    Existing,
}

impl StorageEngine {
    pub fn open(directory: &Path) -> Result<Self, Error> {
        Self::open_directory(directory, OpenMode::CreateOrOpen)
    }

    pub fn open_existing(directory: &Path) -> Result<Self, Error> {
        Self::open_directory(directory, OpenMode::Existing)
    }

    fn open_directory(directory: &Path, mode: OpenMode) -> Result<Self, Error> {
        let allow_create = matches!(mode, OpenMode::CreateOrOpen);
        if allow_create {
            fs::create_dir_all(directory)?;
        }
        let directory = directory.canonicalize()?;
        let lock = lock_instance(&directory)?;
        if directory.join(replication::STANDBY_ROLE).try_exists()? {
            return Err(Error::StandbyRole);
        }
        if directory.join(replication::DEMOTED_ROLE).try_exists()? {
            return Err(Error::DemotedRole);
        }
        let wal_path = directory.join("wal");
        if !allow_create && !wal_path.try_exists()? {
            return Err(Error::MissingWal);
        }
        let can_bootstrap = allow_create && !directory.join(crate::checkpoint::FILE_NAME).try_exists()?;
        let bootstrap_metadata =
            can_bootstrap && Stream::is_pristine_bootstrap(&wal_path).map_err(Error::Wal)?;
        let tablet_path = directory.join("tablet");
        let metadata = if bootstrap_metadata {
            kv::Store::open(&tablet_path)?
        } else {
            kv::Store::open_existing(&tablet_path)?
        };
        let tablets = TabletStore::open_with_store(&tablet_path, metadata.clone()).map_err(Error::Tablet)?;
        let checkpoint = CheckpointStore::recovery_image(&tablets, &directory)?;
        let can_bootstrap_wal = can_bootstrap && tablets.is_empty().map_err(Error::Tablet)?;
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
                wal.create(BaseInfo::ORIGIN, 0).map_err(Error::Wal)?
            }
            Err(error) => return Err(Error::Wal(error)),
        };
        match tablets.pin(tablet_lifecycle::METADATA_TABLET) {
            Ok(_) => {}
            Err(tablet_storage::Error::UnregisteredTablet(_))
                if can_bootstrap
                    && stream.recovery_bounds().map_err(Error::Wal)?.durable_end_lsn == 0
                    && tablets.is_empty().map_err(Error::Tablet)? =>
            {
                tablets.register(tablet_lifecycle::METADATA_TABLET).map_err(Error::Tablet)?;
            }
            Err(error) => return Err(Error::Tablet(error)),
        }
        validate_tablet_wal(&tablets, &stream)?;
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

pub(super) fn lock_instance(directory: &Path) -> io::Result<ExclusiveFile> {
    ExclusiveFile::try_new(
        OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(directory.join("instance.lock"))?,
    )
}

fn validate_tablet_wal(tablets: &TabletStore, stream: &Stream) -> Result<(), Error> {
    let wal = stream.recovery_bounds().map_err(Error::Wal)?;
    let base = stream.base_info(wal.retained_lsn).map_err(Error::Wal)?;
    for tablet in tablets.pin_all().map_err(Error::Tablet)? {
        let Some(root) = tablet.coverage() else {
            continue;
        };
        if root.replay_lsn > wal.durable_end_lsn || root.through > wal.durable_end_scn {
            return Err(Error::TabletWalMismatch(root));
        }
        // WAL before the retained base is covered by the recovery checkpoint.
        // A retained publication position can still be checked against its SCN.
        let matches_wal = if root.replay_lsn < wal.retained_lsn {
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

pub(super) fn replay(
    tablets: &TabletStore,
    stream: &Stream,
    image: Option<&[u8]>,
) -> Result<Recovery, Error> {
    let mut recovery = Recovery::open(stream.clone(), image).map_err(Error::Transaction)?;
    let coverage = tablets
        .physical_coverage(&recovery.required_physical_tablets())
        .map_err(Error::Tablet)?;
    recovery
        .validate_physical_coverage(&coverage)
        .map_err(|error| Error::Tablet(tablet_storage::Error::Transaction(error)))?;
    recovery.enable_history_retention();
    let start = recovery.checkpoint_lsn();
    let tail = stream.recovery_bounds().map_err(Error::Wal)?;
    let mut cursor = stream.cursor(start, false);
    loop {
        match cursor.next(tail.durable_end_scn).map_err(Error::Wal)? {
            Next::Entry if cursor.end_lsn() <= tail.durable_end_lsn => {
                recovery
                    .apply_record_with_effects(
                        cursor.lsn(),
                        cursor.scn(),
                        cursor.payload(),
                        |pending| tablet_lifecycle::install_effects(tablets, &pending.effects),
                    )
                    .map_err(|error| match error {
                        EffectCommitError::Install(error) => error,
                        EffectCommitError::Transaction(error) => Error::Transaction(error),
                    })?;
            }
            Next::End => break,
            _ => return Err(Error::Transaction(transaction::Error::InvalidLog)),
        }
    }
    tablets.bind_pending_transactions(recovery.reader()).map_err(Error::Tablet)?;
    recovery.seal(tail.durable_end_lsn).map_err(Error::Transaction)?;
    for tablet in recovery.live_tablets() {
        tablets.pin(tablet).map_err(Error::Tablet)?;
    }
    Ok(recovery)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn instance_metadata_and_tablets_share_one_store_across_restart() {
        let directory = tempfile::tempdir().unwrap();
        let key = b"another-component/state";
        // A component can have local data before the main WAL is bootstrapped.
        {
            let metadata = kv::Store::open(directory.path().join("tablet")).unwrap();
            let mut write = metadata.begin().unwrap();
            write.put(key, b"initial").unwrap();
            write.commit().unwrap();
        }
        let tablet = {
            let instance = StorageEngine::open(directory.path()).unwrap();
            let metadata = instance.metadata().clone();
            assert_eq!(metadata.get(key).unwrap().as_deref(), Some(b"initial".as_slice()));
            let tablet = instance.allocate_test_tablet();
            let mut write = metadata.begin().unwrap();
            write.put(key, b"updated").unwrap();
            write.commit().unwrap();
            instance.checkpoint().unwrap();
            tablet
        };
        let instance = StorageEngine::open_existing(directory.path()).unwrap();
        assert_eq!(instance.metadata().get(key).unwrap().as_deref(), Some(b"updated".as_slice()));
        instance.tablets().pin(tablet).unwrap();
    }
}
