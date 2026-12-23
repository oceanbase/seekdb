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

use super::{DependencyKind, ObjectAddress, TemporaryNamespace, temporary_schema};
mod brin;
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

mod alteration;
mod typed;
pub use alteration::{ColumnTarget, LockedTree};
mod attribute_edit;
mod attributes;
pub use attributes::RevisionDependencies;
pub use attribute_edit::{AttributeEdit, AttributeOperation};
mod checks;
mod generation;
mod foreign;
pub use foreign::ForeignObject;
mod foreign_key;
mod acl;
pub use acl::{PrivilegeChange, GrantWarning, SequenceAccess, AclKind, ColumnAccess};
pub(crate) use acl::AclRecord;
mod sequence;
mod large_object;
mod truncate;
pub use truncate::TruncateTargets;
mod inherited_checks;
pub use inherited_checks::{CheckInheritance, InheritedCheck};
mod expressions;
pub use expressions::{AffectedExpressions, StoredCheck, StoredIndex, StoredStatistics};
mod composite;
mod comment;
pub use comment::CommentTarget;
mod domain;
mod domain_check;
pub use domain_check::{DomainCheck, DomainValidation};
mod range;
pub use range::RangeSpec;
mod attribute_settings;
pub use attribute_settings::{AttributeSetting, AttributeChange, AttributeColumn};
mod type_name;
mod extension;
pub use extension::{NativeExtension, NATIVE_EXTENSIONS};
mod routine;
mod aggregate;
pub use aggregate::{AggregateSpec, TransitionSpec};
mod trigger;
mod cast;
mod opclass;
mod policy;
mod base_type;
mod operator;
pub use operator::OperatorOptions;
pub use opclass::{FamilyChange, OperatorClassDefinition};
pub use routine::{FunctionChange, FunctionDefinition};
pub use composite::{RecordChange, RecordIndexes};
mod create;
mod options;
pub use catalog_types::change::{InlineIndex, RelationOption, TableDefinition};
mod database;
mod indexes;
mod rename;
mod role;
mod ownership;
pub(crate) use ownership::OwnedRecord;
pub use role::{RoleDefinition, RoleOptions};
mod membership;
pub use membership::{MemberOptions, MembershipChange, MembershipNotice, MembershipRequest};
mod index_tree;
mod statistics;
mod policy;
pub use statistics::{StatisticsDefinition, StatisticsSample};
mod like;
mod ordinary;
mod ordinary_membership;
pub use ordinary::Parents;
pub use like::{CopiedCheck, LikeOptions, TableCopy};
pub use index_tree::{unique_index_name, IndexBuild, PartitionKeyRebuild};
mod inheritance;
mod publication;
mod partition;
mod detach;
mod partition_record;
pub use partition::PartitionEdit;
mod settings;
mod table;
mod types;
mod rule;
mod view;
pub use view::ViewChange;

mod transfer;
mod support;
pub use support::{SupportKind, SupportDefinition};
mod publication_members;
pub use publication_members::{PublicationOptions, PublicationTable};
mod adopt_index;
mod index_selection;
pub use index_selection::ReplicaIdentity;
pub(crate) mod toast;
pub use transfer::SchemaObject;
pub use database::DatabaseDrop;
pub use dependencies::{DependencyClosure, DropBehavior};
pub use indexes::{take_clustered_primary, ConstraintTarget};

pub enum ValidationTarget {
    NotNull(Oid),
    Check { inherit: bool, enforced: bool },
    ForeignKey { id: Oid, parent: Oid },
}
pub use publication::{PersistenceChange, TableChange};
pub use table::{MaintenanceTarget, TableEdit};

impl<'storage> DatabaseCatalog<'storage> {
    /// Stage catalog mutations in the caller's DDL transaction.
    pub fn edit<'ddl>(&self, tx: &'ddl dyn Edit, snapshot: &'ddl dyn View) -> CatalogEdit<'ddl>
    where
        'storage: 'ddl,
    {
        CatalogEdit {
            actor: Oid(10),
            path: crate::SearchPath::empty(),
            reserved_constraints: Default::default(),
            catalog: *self,
            tx,
            snapshot,
        }
    }
}

pub struct CatalogEdit<'a> {
    actor: Oid,
    path: crate::SearchPath<'a>,
    reserved_constraints: std::collections::BTreeSet<String>,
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
    Domain,
    Relation,
    Constraint,
    Both,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IndexRole {
    Primary { inherited: bool },
    Constraint,
    Unique,
    Ordinary,
}

/// A freshly allocated relation may use its OID as its initial local file
/// number. Existing relations must always read relfilenode from pg_class.
#[derive(Clone, Copy)]
pub struct NewRelation {
    oid: Oid,
    tablet: TabletId,
}

impl NewRelation {
    pub fn tablet(&self) -> TabletId {
        self.tablet
    }
}

impl ClusterEdit<'_> {
    fn shared(&self) -> Writer<'_> {
        Writer {
            read: self.catalog.shared(self.snapshot),
            tx: self.tx,
        }
    }
}

impl<'a> CatalogEdit<'a> {
    pub fn with_search_path(mut self, path: crate::SearchPath<'a>) -> Self {
        self.path = path;
        self
    }
}

impl CatalogEdit<'_> {
    /// Explicit constraint names can appear after an unnamed NOT NULL.
    /// Reserve them for this declaration, before writing pg_attribute.
    pub fn reserve_constraints<'a>(&mut self, names: impl Iterator<Item = &'a str>) {
        self.reserved_constraints.extend(names.map(str::to_owned));
    }

    /// Resolve names against the same post-lock snapshot as the staged edit.
    pub fn resolver(&self) -> crate::Resolver<'_, '_> {
        self.writer().read.resolver().with_search_path(self.path)
    }

    fn writer(&self) -> Writer<'_> {
        Writer {
            read: self.catalog.local(self.snapshot),
            tx: self.tx,
        }
    }
    /// Direct catalog DELETE uses the same secondary index keys and
    /// cache invalidations as DROP. Internal ownership edges stay protected.
    pub fn delete_dependency(&self, key: i64) -> Result<(), Error> {
        let writer = self.writer();
        let row = writer.read.require::<Dependency>(key)?;
        if row.deptype != "n" { return Err(Error::UnsupportedConstraint); }
        writer.remove(&row)
    }

    pub fn new_relations(&self, count: usize) -> Result<Vec<NewRelation>, Error> {
        self.writer().ids(count)?.map(|id| {
            let oid = Oid(id.try_into()?);
            Ok(NewRelation { oid, tablet: self.catalog.db.root(oid) })
        }).collect()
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
        self.available_name(class.relnamespace, class.oid, base, generated, scope, None)
    }

    fn available_name(self, namespace: Oid, owner: Oid, base: &str, generated: bool,
        scope: NameScope, reserved: Option<&std::collections::BTreeSet<String>>) -> Result<String, Error> {
        // Include names already assigned within the current CREATE TABLE.
        let snapshot = self.tx.view()?;
        let read = Reader {
            snapshot: snapshot.as_ref(),
            ..self.read
        };
        let constraints = if scope != NameScope::Relation && !generated {
            if scope == NameScope::Domain {
                read.children::<Constraint>(Oid(2666), owner)?
            } else {
                read.constraints(owner)?
            }
        } else {
            Vec::new()
        };
        let mut name = base.to_owned();
        let mut suffix = 0u64;
        loop {
            let collision = if matches!(scope, NameScope::Relation | NameScope::Both)
                && read.class(&name, namespace)?.is_some()
            {
                Error::IndexExists
            } else if reserved.is_some_and(|names| names.contains(&name))
                || constraints.iter().any(|c| c.conname == name)
                || (generated && scope != NameScope::Relation && read.named::<Constraint>(Oid(2664), &name)?
                    .iter().any(|c| c.connamespace == namespace))
            {
                Error::ConstraintExists
            } else {
                return Ok(name);
            };
            if !generated {
                return Err(match collision {
                    Error::IndexExists if scope == NameScope::Both => Error::DuplicateRelation(name),
                    Error::ConstraintExists if scope == NameScope::Domain => {
                        Error::DuplicateDomainConstraint(name, read.require::<TypeDefinition>(owner)?.typname)
                    }
                    Error::ConstraintExists => match read.get::<Class>(owner)? {
                        Some(class) => Error::DuplicateConstraint(name, class.relname),
                        None => Error::ConstraintExists,
                    },
                    other => other,
                });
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

fn generated_name(table: &str, fields: &str, suffix: &str) -> String {
    // Keep the suffix intact and shorten the longer component first.
    let (mut left, mut right) = (table.len(), fields.len());
    while left + right + suffix.len() + 2 > 63 {
        if left > right { left -= 1; } else { right -= 1; }
    }
    let table = &table[..table.floor_char_boundary(left)];
    let fields = &fields[..fields.floor_char_boundary(right)];
    format!("{table}_{fields}_{suffix}")
}
