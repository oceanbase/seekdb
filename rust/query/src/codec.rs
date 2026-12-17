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

//! Catalog form of an analyzed query. Resolve relation identities against
//! one database snapshot. Never consult the current search path on load.

use crate::*;
use catalog_types::Oid;
use ::sql_types::{postgres::routines::Routine, SqlType};
use std::{
    collections::{BTreeMap, BTreeSet},
    num::NonZeroU64,
};

mod format;
mod walk;

/// Only live attributes are present. Keys are one-based pg_attribute.attnum
/// values, including gaps where a dropped column used to be.
pub struct Relation {
    pub schema: Vec<u8>,
    pub name: Vec<u8>,
    pub version: NonZeroU64,
    pub attributes: BTreeMap<i16, (CatalogColumnId, SqlType)>,
}

pub trait Catalog {
    type Error;
    fn relation_by_oid(&self, oid: Oid) -> Result<Relation, Self::Error>;
    fn check_cast(&self, cast: ::sql_types::postgres::routines::Cast) -> Result<(), Self::Error>;
    /// Return the validated signature on the same snapshot as the stored definition.
    fn resolve_procedure(&self, procedure: ProcedureRef) -> Result<Routine, Self::Error>;
}

#[derive(Debug)]
pub enum Error<E> {
    Catalog(E),
    InvalidDefinition,
    Unsupported,
    InvalidEncoding(serde_json::Error),
    UnknownFormat,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Direction {
    Store,
    Load,
}

/// A format tag belongs to the stored tree, independent of the current
/// transaction, schema revision and plan. One catalog row holds one tree.
/// Q8 stores all ordinary functions as OID references with their actual arguments.
const FORMAT: &[u8] = b"Q8\n";

/// One entry per base relation, even for SELECT 1 FROM t. A nonempty
/// set names exactly the attributes used across all scopes and aliases.
pub type References = BTreeMap<Oid, BTreeSet<i16>>;

pub fn encode<C: Catalog>(query: Query<'_>, catalog: &C) -> Result<Vec<u8>, Error<C::Error>> {
    encode_definition(query, catalog).map(|(bytes, _)| bytes)
}

pub fn encode_definition<C: Catalog>(
    mut query: Query<'_>,
    catalog: &C,
) -> Result<(Vec<u8>, References), Error<C::Error>> {
    let mut context = Context::new(catalog, Direction::Store);
    context.query(&mut query)?;
    let mut bytes = FORMAT.to_vec();
    format::write(&mut bytes, &query).map_err(Error::InvalidEncoding)?;
    Ok((bytes, context.references))
}

pub fn decode<C: Catalog>(data: &[u8], catalog: &C) -> Result<Query<'static>, Error<C::Error>> {
    decode_definition(data, catalog).map(|(query, _)| query)
}

pub fn decode_definition<C: Catalog>(
    data: &[u8],
    catalog: &C,
) -> Result<(Query<'static>, References), Error<C::Error>> {
    let data = data.strip_prefix(FORMAT).ok_or(Error::UnknownFormat)?;
    let mut query = serde_json::from_slice(data).map_err(Error::InvalidEncoding)?;
    let mut context = Context::new(catalog, Direction::Load);
    context.query(&mut query)?;
    Ok((query, context.references))
}

enum Slot {
    Base(Oid),
    Output(usize),
}

struct Scope {
    slots: Vec<Slot>,
    targets: usize,
    subqueries: usize,
    // Only a WITH clause adds a level to a CommonTableRef.
    cte_widths: Vec<usize>,
}

struct Context<'a, C> {
    catalog: &'a C,
    direction: Direction,
    relations: BTreeMap<Oid, Relation>,
    references: References,
    attribute_numbers: BTreeMap<(Oid, u64), i16>,
    levels: Vec<Scope>,
}

impl<'a, C: Catalog> Context<'a, C> {
    fn new(catalog: &'a C, direction: Direction) -> Self {
        Self {
            catalog,
            direction,
            relations: BTreeMap::new(),
            references: References::new(),
            attribute_numbers: BTreeMap::new(),
            levels: Vec::new(),
        }
    }

    fn table(&mut self, table: &mut RelationRef<'_>) -> Result<(), Error<C::Error>> {
        if table.index_hints.is_some()
            || table.partitions.is_some()
            || table.sampling.is_some()
            || table.snapshot.is_some()
        {
            return Err(Error::Unsupported);
        }
        let oid = table.id;
        if let std::collections::btree_map::Entry::Vacant(entry) = self.relations.entry(oid) {
            let relation = self.catalog.relation_by_oid(oid).map_err(Error::Catalog)?;
            if self.direction == Direction::Store {
                for (&number, (id, _)) in &relation.attributes {
                    if self.attribute_numbers.insert((oid, id.0), number).is_some() {
                        return Err(Error::InvalidDefinition);
                    }
                }
            }
            self.references.entry(oid).or_default();
            entry.insert(relation);
        }
        let relation = &self.relations[&oid];
        match self.direction {
            Direction::Store if table.version != relation.version => {
                return Err(Error::InvalidDefinition)
            }
            Direction::Store => {}
            Direction::Load => {
                table.version = relation.version;
                table.schema.clone_from(&relation.schema);
                table.name.clone_from(&relation.name);
            }
        }
        Ok(())
    }

    fn scope(&self, levels: usize) -> Result<&Scope, Error<C::Error>> {
        self.levels
            .iter()
            .rev()
            .nth(levels)
            .ok_or(Error::InvalidDefinition)
    }

    fn column(&mut self, reference: &mut ColumnRef, levels: usize) -> Result<(), Error<C::Error>> {
        let scope = self.scope(levels)?;
        let ColumnRef::Column(var) = reference else {
            return Ok(());
        };
        let slot = scope
            .slots
            .get(var.relation.0)
            .ok_or(Error::InvalidDefinition)?;
        let oid = match slot {
            Slot::Base(oid) => oid,
            Slot::Output(width) => {
                return match var.identity {
                    ColumnIdentity::Output(index) if index.0 < *width => Ok(()),
                    _ => Err(Error::InvalidDefinition),
                }
            }
        };
        let columns = &self.relations[oid].attributes;
        let num = match (self.direction, var.identity) {
            (Direction::Store, ColumnIdentity::Catalog(id)) => *self
                .attribute_numbers
                .get(&(*oid, id.0))
                .ok_or(Error::InvalidDefinition)?,
            (Direction::Load, ColumnIdentity::Attribute(num)) => num,
            _ => return Err(Error::InvalidDefinition),
        };
        let (id, declaration) = columns.get(&num).ok_or(Error::InvalidDefinition)?;
        if num <= 0 || &var.column_type.sql_type != declaration {
            return Err(Error::InvalidDefinition);
        }
        let oid = *oid;
        self.references.entry(oid).or_default().insert(num);
        var.identity = match self.direction {
            Direction::Store => ColumnIdentity::Attribute(num),
            Direction::Load => ColumnIdentity::Catalog(*id),
        };
        Ok(())
    }
}
