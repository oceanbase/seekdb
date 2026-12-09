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

//! Durable selection and lifetime of the SSTables referenced by tablet metadata.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use storage_io::{
    BlockConfig, BlockError, BlockFile, BlockObjectRef, GrowthPolicy, SpaceBudget,
    UnmarkedBlockFile,
};
use transaction::TabletId;

use crate::{prefix, sstable};

const MANIFEST_KEY: u8 = 10;
const REFERENCE_SIZE: usize = 24;

#[derive(Debug)]
pub enum Error {
    Metadata(kv::Error),
    Storage(sstable::Error),
    Corrupt,
    Stale,
    Fenced,
    CommitUnknown(Box<Error>),
}

impl From<kv::Error> for Error {
    fn from(error: kv::Error) -> Self {
        Self::Metadata(error)
    }
}

impl From<sstable::Error> for Error {
    fn from(error: sstable::Error) -> Self {
        Self::Storage(error)
    }
}

impl From<BlockError> for Error {
    fn from(error: BlockError) -> Self {
        Self::Storage(error.into())
    }
}

type Result<T> = std::result::Result<T, Error>;
type Identity = (u64, u64);
type Tables = HashMap<Identity, Arc<sstable::Sstable>>;

pub struct Store {
    metadata: kv::Store,
    data: BlockFile,
    state: Mutex<State>,
}

struct State {
    tables: Arc<Tables>,
    fenced: bool,
}

/// Keeps the exact metadata generation and every table it can name alive.
pub struct Snapshot {
    metadata: kv::Snapshot,
    tables: Arc<Tables>,
}

impl Store {
    pub fn open(
        metadata: kv::Store,
        path: &Path,
        config: BlockConfig,
        budget: SpaceBudget,
    ) -> Result<Self> {
        let (current, fallback) = metadata.recovery_snapshots()?;
        let references = reachable(&current, fallback.as_ref())?;
        let mut file = if references.is_empty() {
            UnmarkedBlockFile::open(
                path,
                config,
                budget,
                file_io::DirectoryDurability::Required,
                &mut file_io::DirectorySyncSummary::default(),
            )?
        } else {
            UnmarkedBlockFile::open_existing(path, config)?
        };
        let mut tables = Tables::new();
        for (id, (tablet, reference)) in references {
            tables.insert(
                id,
                Arc::new(sstable::Sstable::recover(&mut file, tablet, reference)?),
            );
        }
        let data = file.finish_marking()?;
        Ok(Self {
            metadata,
            data,
            state: Mutex::new(State {
                tables: Arc::new(tables),
                fenced: false,
            }),
        })
    }

    pub fn writer(
        &self,
        tablet: TabletId,
        macroblock_limit: usize,
        growth: GrowthPolicy,
        budget: SpaceBudget,
    ) -> Result<sstable::Writer<'_>> {
        let state = self.state.lock().map_err(|_| Error::Fenced)?;
        if state.fenced {
            return Err(Error::Fenced);
        }
        Ok(sstable::Writer::new(
            &self.data,
            tablet,
            macroblock_limit,
            growth,
            budget,
        )?)
    }

    pub fn snapshot(&self) -> Result<Snapshot> {
        let state = self.state.lock().map_err(|_| Error::Fenced)?;
        if state.fenced {
            return Err(Error::Fenced);
        }
        Ok(Snapshot {
            metadata: self.metadata.snapshot()?,
            tables: Arc::clone(&state.tables),
        })
    }

    /// Select already durable tables together with associated tablet metadata.
    /// All changes to the reserved manifest keyspace go through this method.
    pub fn publish(
        &self,
        tablet: TabletId,
        expected: &[BlockObjectRef],
        tables: &[Arc<sstable::Sstable>],
        update_metadata: impl FnOnce(&mut kv::Transaction<'_>) -> kv::Result<()>,
    ) -> Result<()> {
        self.publish_group([(tablet, expected, tables)], update_metadata)
    }

    pub(crate) fn publish_group<'a>(
        &self,
        replacements: impl IntoIterator<
            Item = (TabletId, &'a [BlockObjectRef], &'a [Arc<sstable::Sstable>]),
        >,
        update_metadata: impl FnOnce(&mut kv::Transaction<'_>) -> kv::Result<()>,
    ) -> Result<()> {
        let mut state = self.state.lock().map_err(|_| Error::Fenced)?;
        if state.fenced {
            return Err(Error::Fenced);
        }
        let mut tablets = HashSet::new();
        let mut candidates = (*state.tables).clone();
        let mut txn = self.metadata.begin()?;
        for (tablet, expected, tables) in replacements {
            if tablet.0 == 0 || !tablets.insert(tablet.0) {
                return Err(Error::Corrupt);
            }
            let mut replacement = Vec::new();
            let mut ids = HashSet::new();
            for table in tables {
                let reference = table.reference();
                if table.tablet() != tablet
                    || !table.belongs_to(&self.data)
                    || !ids.insert(identity(reference))
                {
                    return Err(Error::Corrupt);
                }
                replacement.extend_from_slice(&reference.encode());
                candidates.insert(identity(reference), Arc::clone(table));
            }
            let key = prefix(MANIFEST_KEY, tablet);
            let old = txn.get(&key)?;
            if decode(old.as_deref())?.as_slice() != expected {
                return Err(Error::Stale);
            }
            if replacement.is_empty() {
                txn.delete(&key)?;
            } else {
                txn.put(&key, &replacement)?;
            }
        }
        update_metadata(&mut txn)?;
        state.tables = Arc::new(candidates);
        if let Err(error) = txn.commit() {
            state.fenced = true;
            return Err(Error::CommitUnknown(Box::new(error.into())));
        }
        if let Err(error) = self.refresh(&mut state) {
            state.fenced = true;
            return Err(Error::CommitUnknown(Box::new(error)));
        }
        Ok(())
    }

    /// Release superseded tables after metadata publication replaces a recovery root.
    pub fn reclaim_superseded(&self) -> Result<()> {
        let mut state = self.state.lock().map_err(|_| Error::Fenced)?;
        if state.fenced {
            return Err(Error::Fenced);
        }
        if let Err(error) = self.refresh(&mut state) {
            state.fenced = true;
            return Err(error);
        }
        Ok(())
    }

    fn refresh(&self, state: &mut State) -> Result<()> {
        let (current, fallback) = self.metadata.recovery_snapshots()?;
        let references = reachable(&current, fallback.as_ref())?;
        let mut selected = Tables::new();
        for (id, (tablet, reference)) in references {
            selected.insert(id, Arc::clone(find(&state.tables, tablet, reference)?));
        }
        state.tables = Arc::new(selected);
        Ok(())
    }
}

impl Snapshot {
    pub fn metadata(&self) -> &kv::Snapshot {
        &self.metadata
    }

    pub fn tables(&self, tablet: TabletId) -> Result<Vec<Arc<sstable::Sstable>>> {
        let bytes = self.metadata.get(&prefix(MANIFEST_KEY, tablet))?;
        decode(bytes.as_deref())?
            .into_iter()
            .map(|reference| find(&self.tables, tablet, reference).map(Arc::clone))
            .collect()
    }
}

fn reachable(
    selected: &kv::Snapshot,
    fallback: Option<&kv::Snapshot>,
) -> Result<HashMap<Identity, (TabletId, BlockObjectRef)>> {
    let mut tables = HashMap::new();
    for snapshot in std::iter::once(selected).chain(fallback) {
        for record in snapshot.scan(kv::Range::prefix(&[MANIFEST_KEY]))? {
            let (key, bytes) = record?;
            let raw = key
                .get(1..)
                .and_then(|bytes| bytes.try_into().ok())
                .ok_or(Error::Corrupt)?;
            let tablet = TabletId(u64::from_be_bytes(raw));
            if tablet.0 == 0 {
                return Err(Error::Corrupt);
            }
            for reference in decode(Some(&bytes))? {
                let owner = (tablet, reference);
                if tables
                    .insert(identity(reference), owner)
                    .is_some_and(|previous| previous != owner)
                {
                    return Err(Error::Corrupt);
                }
            }
        }
    }
    Ok(tables)
}

fn decode(bytes: Option<&[u8]>) -> Result<Vec<BlockObjectRef>> {
    let Some(bytes) = bytes else {
        return Ok(Vec::new());
    };
    if bytes.is_empty() || !bytes.len().is_multiple_of(REFERENCE_SIZE) {
        return Err(Error::Corrupt);
    }
    let mut ids = HashSet::new();
    bytes
        .chunks_exact(REFERENCE_SIZE)
        .map(|entry| {
            let reference = BlockObjectRef::decode(entry)?;
            if !ids.insert(identity(reference)) {
                return Err(Error::Corrupt);
            }
            Ok(reference)
        })
        .collect()
}

fn identity(reference: BlockObjectRef) -> Identity {
    (reference.first.index(), reference.first.generation())
}

fn find(
    tables: &Tables,
    tablet: TabletId,
    reference: BlockObjectRef,
) -> Result<&Arc<sstable::Sstable>> {
    tables
        .get(&identity(reference))
        .filter(|table| table.tablet() == tablet && table.reference() == reference)
        .ok_or(Error::Corrupt)
}
