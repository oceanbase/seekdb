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

//! Layouts share the metadata tablet's ordinary MVCC, WAL and checkpoint.
//! Keys 0..=2 belong to application metadata. Tablet IDs identify incarnations.

use storage_row::Layout;
use transaction::{Mutation, Snapshot, TabletId, Transaction};

use crate::{Error, StorageEngine, METADATA_TABLET};

pub const LAYOUT_PREFIX: u8 = 3;

fn key(tablet: TabletId) -> [u8; 9] {
    let mut key = [LAYOUT_PREFIX; 9];
    key[1..].copy_from_slice(&tablet.0.to_be_bytes());
    key
}

impl StorageEngine {
    /// Stage alongside catalog publication or retirement in the same DDL transaction.
    pub fn stage_layout(
        &self,
        tx: &Transaction,
        tablet: TabletId,
        layout: Option<&Layout>,
    ) -> Result<(), Error> {
        if tablet.0 <= METADATA_TABLET.0 {
            return Err(Error::InvalidTabletEffect);
        }
        let key = key(tablet);
        let value = layout.map(Layout::encode);
        let mutation = match value.as_deref() {
            Some(bytes) if bytes.len() <= tablet_storage::MAX_ROW_BYTES => {
                Mutation::put(&key, bytes)
            }
            Some(_) => return Err(Error::InvalidTabletEffect),
            None => Mutation::delete_storage_key(&key),
        };
        let stmt = self
            .engine
            .begin_statement(tx)
            .map_err(Error::Transaction)?;
        let written = self
            .engine
            .write_statement_batch(tx, &stmt, METADATA_TABLET, &[mutation]);
        let end = self.engine.end_statement(tx, &stmt, written.is_err());
        written.map_err(Error::Transaction)?;
        end.map_err(Error::Transaction)
    }

    /// Read with the job's pinned snapshot. The returned description owns its bytes.
    pub fn physical_layout(
        &self,
        tablet: TabletId,
        snapshot: &Snapshot,
    ) -> Result<Option<Layout>, Error> {
        let read = self
            .tablets
            .pin_read(METADATA_TABLET, snapshot)
            .map_err(Error::Tablet)?;
        read.get_many(&[&key(tablet)])
            .map_err(Error::Tablet)?
            .pop()
            .flatten()
            .map(|row| Layout::decode(&row.value).ok_or(Error::InvalidTabletEffect))
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use storage_row::{Column, Kind};
    use transaction::Isolation;

    #[test]
    fn layout_visibility_follows_the_ddl_decision_across_checkpoint_and_replay() {
        let dir = tempfile::tempdir().unwrap();
        let engine = StorageEngine::open(dir.path()).unwrap();
        let key = Column {
            id: 16,
            kind: Kind::Signed64,
            nullable: false,
            added: 0,
            dropped: None,
            missing: None,
        };
        let first = Layout::new(0, vec![key.clone()]).unwrap();
        let next = Layout::new(
            1,
            vec![
                key,
                Column {
                    id: 17,
                    kind: Kind::Bytes,
                    nullable: false,
                    added: 1,
                    dropped: None,
                    missing: Some(b"original".to_vec()),
                },
            ],
        )
        .unwrap();
        let tablet = {
            let create = engine
                .engine
                .begin(Isolation::ReadCommitted, false)
                .unwrap();
            let tablet = engine.stage_create_tablet(&create).unwrap();
            engine.stage_layout(&create, tablet, Some(&first)).unwrap();
            engine.commit(&create).unwrap();
            engine.checkpoint().unwrap();
            let old = engine.engine.snapshot(None).unwrap();
            for commit in [false, true] {
                let tx = engine
                    .engine
                    .begin(Isolation::ReadCommitted, false)
                    .unwrap();
                engine
                    .stage_tablet_write_revision(&tx, tablet, std::num::NonZeroU64::new(2).unwrap())
                    .unwrap();
                engine.stage_layout(&tx, tablet, Some(&next)).unwrap();
                let live = || {
                    engine
                        .physical_layout(tablet, &engine.engine.snapshot(None).unwrap())
                        .unwrap()
                        .unwrap()
                };
                assert_eq!(live(), first);
                if commit {
                    engine.commit(&tx).unwrap();
                    assert_eq!(live(), next);
                } else {
                    engine.engine.abort(&tx).unwrap();
                    assert_eq!(live(), first);
                }
            }
            assert_eq!(
                engine.physical_layout(tablet, &old).unwrap().unwrap(),
                first
            );
            tablet
        };
        drop(engine);
        let engine = StorageEngine::open_existing(dir.path()).unwrap();
        let before_drop = engine.engine.snapshot(None).unwrap();
        assert_eq!(
            engine
                .physical_layout(tablet, &before_drop)
                .unwrap()
                .unwrap(),
            next
        );
        let tx = engine
            .engine
            .begin(Isolation::ReadCommitted, false)
            .unwrap();
        engine.stage_retire_tablets(&tx, &[tablet]).unwrap();
        engine.stage_layout(&tx, tablet, None).unwrap();
        engine.commit(&tx).unwrap();
        engine.checkpoint().unwrap();
        assert_eq!(
            engine
                .physical_layout(tablet, &before_drop)
                .unwrap()
                .unwrap(),
            next
        );
        assert_eq!(
            engine
                .physical_layout(tablet, &engine.engine.snapshot(None).unwrap())
                .unwrap(),
            None
        );
    }
}
