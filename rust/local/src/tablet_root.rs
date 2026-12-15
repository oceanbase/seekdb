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

//! Durable tablet-root records in LocalStore.
use crate::records::{self, Cell, Error, Result, Schema};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Block = 0,
    EmptyShell = 1,
    Descriptor = 4,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owner {
    Legacy,
    Rust,
}

pub struct Root {
    pub id: u64,
    pub kind: Kind,
    pub owner: Owner,
    pub bytes: Vec<u8>,
}

fn key(schema: &Schema, id: u64) -> Result<Vec<u8>> {
    if id == 0 {
        return Err(Error::Invalid);
    }
    schema.row_key(&[
        Cell::Integer(id as i64),
        Cell::Integer(0),
        Cell::Blob(Vec::new()),
    ])
}

fn corrupt() -> Error {
    Error::Storage(kv_api::Error::Corrupt("invalid tablet root record"))
}

fn decode(schema: &Schema, actual_key: &[u8], bytes: &[u8]) -> Result<Root> {
    let row = records::decode(schema, bytes)?;
    let [Cell::Integer(id), Cell::Integer(kind), Cell::Blob(bytes)] =
        <[Cell; 3]>::try_from(row).map_err(|_| corrupt())?
    else {
        return Err(corrupt());
    };
    let id = id as u64;
    let (kind, owner) = match kind {
        0 => (Kind::Block, Owner::Legacy),
        1 => (Kind::EmptyShell, Owner::Legacy),
        2 => (Kind::Block, Owner::Rust),
        3 => (Kind::EmptyShell, Owner::Rust),
        4 => (Kind::Descriptor, Owner::Rust),
        _ => return Err(corrupt()),
    };
    if id == 0 || bytes.is_empty() || actual_key != key(schema, id)? {
        return Err(corrupt());
    }
    Ok(Root { id, kind, owner, bytes })
}

pub fn publish(
    store: &dyn kv_api::Backend,
    schema: &Schema,
    id: u64,
    kind: Kind,
    create_owner: Option<Owner>,
    bytes: &[u8],
) -> Result<()> {
    if bytes.is_empty() {
        return Err(Error::Invalid);
    }
    let key = key(schema, id)?;
    let mut write = store.begin()?;
    let owner = match write.get(&key)? {
        Some(previous) => {
            let root = decode(schema, &key, &previous)?;
            if let Some(owner) = create_owner {
                // A replay that finds a staged root must still await its durability.
                write.commit()?;
                return if owner == root.owner { Ok(()) } else { Err(Error::Duplicate) };
            }
            root.owner
        }
        None => create_owner.unwrap_or(Owner::Legacy),
    };
    let tag = match (kind, owner) {
        (Kind::Descriptor, Owner::Rust) => 4,
        (Kind::Descriptor, Owner::Legacy) => return Err(Error::Invalid),
        _ => kind as i64 + if owner == Owner::Rust { 2 } else { 0 },
    };
    let row = [
        Cell::Integer(id as i64),
        Cell::Integer(tag),
        Cell::Blob(bytes.to_vec()),
    ];
    write.put(&key, &records::encode(&row)?)?;
    write.commit()?;
    Ok(())
}

pub fn remove(store: &dyn kv_api::Backend, schema: &Schema, id: u64) -> Result<()> {
    let key = key(schema, id)?;
    let mut write = store.begin()?;
    write.delete(&key)?;
    write.commit()?;
    Ok(())
}

pub fn get(store: &dyn kv_api::Backend, schema: &Schema, id: u64) -> Result<Option<Root>> {
    let key = key(schema, id)?;
    store
        .snapshot()?
        .get(&key)?
        .map(|bytes| decode(schema, &key, &bytes))
        .transpose()
}

/// Keep one metadata snapshot pinned for the complete startup enumeration.
pub fn visit(
    store: &dyn kv_api::Backend,
    schema: &Schema,
    mut visitor: impl FnMut(Root) -> bool,
) -> Result<()> {
    let snapshot = store.snapshot()?;
    for row in snapshot.scan(kv_api::Range::prefix(&schema.prefix(None)?))? {
        let (key, bytes) = row?;
        if !visitor(decode(schema, &key, &bytes)?) {
            break;
        }
    }
    Ok(())
}
