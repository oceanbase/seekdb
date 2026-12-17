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

use super::{DependencyKind, ObjectAddress};
mod dependencies;
mod namespace;
use super::records::*;
use super::storage::*;
use super::RelationVersion;
use super::{
    bootstrap, check_name, ClusterCatalog, DatabaseCatalog, Error, Index, Oid, Table, TableName,
    VersionedColumns, DEFAULT_DATABASE,
};
use catalog_types::change::NotNullName;
use catalog_storage::{Edit, View};
use storage_row::TabletId;

mod attributes;
mod create;
mod database;
mod indexes;
mod publication;
mod table;
mod types;
mod view;

pub use create::{InlineIndex, TableDefinition};
pub use database::DatabaseDrop;
pub use dependencies::{DependencyClosure, DropBehavior};
pub use indexes::ConstraintTarget;
pub use publication::TableChange;
pub use table::TableEdit;

impl<'storage> DatabaseCatalog<'storage> {
    /// Stage catalog mutations in the caller's DDL transaction.
    pub fn edit<'ddl>(&self, tx: &'ddl dyn Edit, snapshot: &'ddl dyn View) -> CatalogEdit<'ddl>
    where
        'storage: 'ddl,
    {
        CatalogEdit {
            catalog: *self,
            tx,
            snapshot,
        }
    }
}

pub struct CatalogEdit<'a> {
    catalog: DatabaseCatalog<'a>,
    tx: &'a dyn Edit,
    snapshot: &'a dyn View,
}

impl ClusterCatalog {
    /// Stage catalog mutations in the caller's DDL transaction.
    pub fn edit<'ddl>(&self, tx: &'ddl dyn Edit, snapshot: &'ddl dyn View) -> ClusterEdit<'ddl>
    {
        ClusterEdit {
            catalog: *self,
            tx,
            snapshot,
        }
    }
}

pub struct ClusterEdit<'a> {
    catalog: ClusterCatalog,
    tx: &'a dyn Edit,
    snapshot: &'a dyn View,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NameScope {
    Relation,
    Constraint,
    Both,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IndexRole {
    Primary,
    Constraint,
    Unique,
    Ordinary,
}

impl ClusterEdit<'_> {
    fn shared(&self) -> Writer<'_> {
        Writer {
            read: self.catalog.shared(self.snapshot),
            tx: self.tx,
        }
    }
}

impl CatalogEdit<'_> {
    fn writer(&self) -> Writer<'_> {
        Writer {
            read: self.catalog.local(self.snapshot),
            tx: self.tx,
        }
    }
    pub fn new_tablets(&self, count: usize) -> Result<Vec<TabletId>, Error> {
        self.writer()
            .ids(count)?
            .map(|id| Ok(self.catalog.db.tablet(LocalTabletId(id.try_into()?))))
            .collect()
    }
}

impl Writer<'_> {
    fn object_name(
        self,
        class: &Class,
        base: &str,
        generated: bool,
        scope: NameScope,
    ) -> Result<String, Error> {
        // Include names already assigned within the current CREATE TABLE.
        let snapshot = self.tx.view()?;
        let read = Reader {
            snapshot: snapshot.as_ref(),
            ..self.read
        };
        let constraints = if scope != NameScope::Relation {
            read.constraints(class.oid)?
        } else {
            Vec::new()
        };
        let mut name = base.to_owned();
        let mut suffix = 0u64;
        loop {
            let collision = if scope != NameScope::Constraint
                && read.class(&name, class.relnamespace)?.is_some()
            {
                Error::IndexExists
            } else if constraints.iter().any(|c| c.conname == name) {
                Error::ConstraintExists
            } else {
                return Ok(name);
            };
            if !generated {
                return Err(collision);
            }
            suffix = suffix.checked_add(1).ok_or(Error::IdExhausted)?;
            name = format!("{base}{suffix}");
        }
    }
}

#[cfg(feature = "catalog-test")]
impl CatalogEdit<'_> {
    /// SQL cannot modify protected catalog rows. Tests use the real writer
    /// inside a transaction that is rolled back after binding and execution.
    pub fn replace_operator_procedure_for_test(
        &self,
        operator: Oid,
        procedure: Oid,
    ) -> Result<(), Error> {
        let writer = self.writer();
        let old = writer.read.require::<Operator>(operator)?;
        let new = Operator {
            oprcode: procedure,
            ..old.clone()
        };
        writer.change(Some(&old), Some(&new))
    }

    pub fn rename_procedure_for_test(&self, procedure: Oid, name: &str) -> Result<(), Error> {
        let writer = self.writer();
        let old = writer.read.require::<Proc>(procedure)?;
        let renamed = Proc { proname: name.into(), ..old.clone() };
        writer.change(Some(&old), Some(&renamed))
    }

    pub fn replace_aggregate_transition_for_test(
        &self,
        aggregate: Oid,
        transition: Oid,
        initial_value: Option<&str>,
    ) -> Result<(), Error> {
        let writer = self.writer();
        let old = writer.read.require::<Aggregate>(aggregate)?;
        let changed = Aggregate {
            aggtransfn: transition,
            agginitval: initial_value.map(str::to_owned),
            ..old.clone()
        };
        writer.change(Some(&old), Some(&changed))
    }

    pub fn restrict_cast_for_test(&self, oid: Oid) -> Result<(), Error> {
        let writer = self.writer();
        let old = writer.read.require::<Cast>(oid)?;
        let changed = Cast {
            castcontext: ::sql_types::postgres::routines::Coercion::Explicit,
            ..old.clone()
        };
        writer.change(Some(&old), Some(&changed))
    }

    pub fn insert_cast_for_test(&self, source: Oid, target: Oid, function: Oid) -> Result<(), Error> {
        let writer = self.writer();
        writer.insert(&Cast {
            oid: writer.oid()?,
            castsource: source,
            casttarget: target,
            castfunc: function,
            castcontext: ::sql_types::postgres::routines::Coercion::Explicit,
            castmethod: CastMethod::Function,
        })
    }
}
