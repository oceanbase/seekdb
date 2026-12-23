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

use super::*;
use crate::edit::{AclRecord, OwnedRecord};
mod opclass;
use std::collections::{BTreeMap, BTreeSet};

fn ensure(valid: bool) -> Result<()> {
    valid.then_some(()).ok_or(Error::InvalidCatalog)
}

impl Reader<'_> {
    pub(super) fn verify_ownership(self) -> Result<()> {
        let mut owners = self.all::<SharedDependency>()?;
        let root = self.require::<Role>(Oid(10))?;
        ensure(root.rolname == "root" && root.rolsuper == 1 && root.rolinherit == 1 && root.rolcanlogin == 1)?;
        for &(id, name) in Role::BUILTINS {
            let role = self.require::<Role>(id)?;
            ensure(role.rolname == name && role.rolsuper == 0 && role.rolinherit == 1 && role.rolcanlogin == 0)?;
        }
        for role in self.all::<Role>()? {
            ensure([
                role.rolsuper, role.rolinherit, role.rolcreaterole, role.rolcreatedb,
                role.rolcanlogin, role.rolreplication, role.rolbypassrls,
            ].into_iter().all(|flag| matches!(flag, 0 | 1)))?;
            ensure((-1..=i64::from(i32::MAX)).contains(&role.rolconnlimit))?;
            if role.oid != root.oid && !Role::BUILTINS.iter().any(|(id, _)| role.oid == *id) {
                ensure(role.oid >= Oid(crate::FIRST))?;
                crate::check_name(&role.rolname)?;
            }
        }
        self.verify_memberships(&mut owners)?;
        for space in self.all::<Tablespace>()? {
            if space.oid < Oid(crate::FIRST) {
                continue;
            }
            crate::check_name(&space.spcname)?;
            self.require::<Role>(space.spcowner)?;
            let slot = owners.iter().position(|d| d._key == i64::from(space.oid))
                .ok_or(Error::InvalidCatalog)?;
            let edge = owners.swap_remove(slot);
            ensure(edge.dbid == Oid::INVALID && edge.classid == Tablespace::DEF.oid
                && edge.objid == space.oid && edge.objsubid == 0 && edge.deptype == "o"
                && edge.refclassid == Role::DEF.oid && edge.refobjid == space.spcowner)?;
        }
        for db in self.all::<Database>()? {
            self.verify_acl(&db)?;
            self.require::<Role>(db.datdba)?;
            ensure(db.datallowconn == 1)?;
            let slot = owners
                .iter()
                .position(|d| d._key == i64::from(db.oid))
                .ok_or(Error::InvalidCatalog)?;
            let edge = owners.swap_remove(slot);
            ensure(
                edge.dbid == Oid::INVALID
                    && edge.classid == Oid(1262)
                    && edge.objid == db.oid
                    && edge.refclassid == Oid(1260)
                    && edge.refobjid == db.datdba
                    && edge.deptype == "o",
            )?;
        }
        for row in self.all::<DbRoleSetting>()? {
            if row.setdatabase != Oid::INVALID {
                self.require::<Database>(row.setdatabase)?;
            }
            if row.setrole != Oid::INVALID {
                self.require::<Role>(row.setrole)?;
            }
            row.settings()?;
        }
        for edge in owners {
            if edge.objsubid != 0 {
                ensure(edge.classid == Class::DEF.oid && edge.deptype == "a"
                    && edge.dbid != Oid::INVALID && ((1..=32767).contains(&edge.objsubid)
                        || Attribute::is_system_number(edge.objsubid)))?;
            }
            if edge.dbid == Oid::INVALID {
                ensure(edge.classid == Database::DEF.oid && edge.deptype == "a"
                    && edge.refclassid == Role::DEF.oid
                    && self.acl_roles(&self.require::<Database>(edge.objid)?)?.contains(&edge.refobjid))?;
                continue;
            }
            let database = self.require::<Database>(edge.dbid)?;
            let local = self.database(&database.datname)?;
            if edge.deptype == "r" && edge.classid == Policy::DEF.oid {
                let policy = local.require::<Policy>(edge.objid)?;
                self.require::<Role>(edge.refobjid)?;
                ensure(edge.refclassid == Role::DEF.oid && policy.polroles.trim_matches(['{', '}'])
                    .split(',').any(|id| id == edge.refobjid.to_string()))?;
                continue;
            }
            if edge.deptype == "a" {
                ensure(edge.refclassid == Role::DEF.oid)?;
                let roles = match edge.classid {
                    id if id == Class::DEF.oid && edge.objsubid != 0 => {
                        let class = local.require::<Class>(edge.objid)?;
                        let attr = local.require::<Attribute>(Attribute::key_for(edge.objid, edge.objsubid.try_into()?))?;
                        local.column_acl_roles(&class, &attr)?
                    }
                    id if id == Class::DEF.oid => local.acl_roles(&local.require::<Class>(edge.objid)?)?,
                    id if id == Namespace::DEF.oid => local.acl_roles(&local.require::<Namespace>(edge.objid)?)?,
                    id if id == DefaultAcl::DEF.oid => local.acl_roles(&local.require::<DefaultAcl>(edge.objid)?)?,
                    id if id == Language::DEF.oid => local.acl_roles(&local.require::<Language>(edge.objid)?)?,
                    id if id == LargeObject::DEF.oid => local.acl_roles(&local.require::<LargeObjectMetadata>(edge.objid)?)?,
                    id if id == Proc::DEF.oid => local.acl_roles(&local.require::<Proc>(edge.objid)?)?,
                    id if id == TypeDefinition::DEF.oid => local.acl_roles(&local.require::<TypeDefinition>(edge.objid)?)?,
                    _ => return Err(Error::InvalidCatalog),
                };
                ensure(roles.contains(&edge.refobjid))?;
                continue;
            }
            let expected = match edge.classid {
                id if id == DefaultAcl::DEF.oid => local.require::<DefaultAcl>(edge.objid)?.owner_dependency(edge.dbid),
                id if id == Namespace::DEF.oid => local.require::<Namespace>(edge.objid)?.owner_dependency(edge.dbid),
                id if id == Class::DEF.oid => local.require::<Class>(edge.objid)?.owner_dependency(edge.dbid),
                id if id == LargeObject::DEF.oid => local.require::<LargeObjectMetadata>(edge.objid)?.owner_dependency(edge.dbid),
                id if id == Proc::DEF.oid => local.require::<Proc>(edge.objid)?.owner_dependency(edge.dbid),
                id if id == TypeDefinition::DEF.oid => {
                    let ty = local.require::<TypeDefinition>(edge.objid)?;
                    if ty.typtype == "c" {
                        local.require::<Class>(ty.typrelid)?.owner_dependency(edge.dbid)
                    } else {
                        ty.owner_dependency(edge.dbid)
                    }
                }
                id if id == Operator::DEF.oid => local.require::<Operator>(edge.objid)?.owner_dependency(edge.dbid),
                id if id == Statistics::DEF.oid => local.require::<Statistics>(edge.objid)?.owner_dependency(edge.dbid),
                id if id == Publication::DEF.oid => local.require::<Publication>(edge.objid)?.owner_dependency(edge.dbid),
                _ => return Err(Error::InvalidCatalog),
            };
            ensure(expected == Some(edge))?;
        }
        Ok(())
    }

    fn verify_acl(self, row: &impl AclRecord) -> Result<()> {
        if row.acl().is_none() { return Ok(()); }
        let mut expected = self.acl_roles(row)?;
        for edge in self.acl_dependencies(row)? {
            ensure(expected.remove(&edge.refobjid))?;
        }
        ensure(expected.is_empty())
    }

    fn verify_owner(self, row: &impl OwnedRecord) -> Result<()> {
        if let Some(edge) = row.owner_dependency(Oid(self.db.0)) {
            self.require::<Role>(edge.refobjid)?;
            ensure(self.require::<SharedDependency>(edge._key)? == edge)?;
        }
        Ok(())
    }

    /// Consume complete edges, including subobject identity. Only the current
    /// single-column constraints require a unique owning column.
    pub(super) fn verify_dependencies(self) -> Result<()> {
        for namespace in self.all::<Namespace>()? {
            self.verify_owner(&namespace)?;
            self.verify_acl(&namespace)?;
        }
        for publication in self.all::<Publication>()? {
            self.verify_owner(&publication)?;
        }
        use DependencyKind::{Auto, Internal, Normal};
        use ObjectAddress as Address;
        let mut edges = BTreeSet::new();
        let mut trigger_references = BTreeMap::<Address, Vec<Address>>::new();
        let mut trigger_relations = BTreeMap::<Address, Vec<Address>>::new();
        let mut constraint_columns = BTreeMap::new();
        let mut key_columns = BTreeMap::<Oid, Vec<i32>>::new();
        for row in self.all::<Dependency>()? {
            let edge = row.edge()?;
            if edge.kind == Internal
                && edge.dependent.class_id == Class::DEF.oid
                && edge.dependent.sub_id > 0
                && edge.referenced == edge.dependent.parent()
            {
                key_columns
                    .entry(edge.dependent.object_id)
                    .or_default()
                    .push(edge.dependent.sub_id);
                continue;
            }
            if edge.dependent.class_id == Constraint::DEF.oid && edge.kind == Auto {
                constraint_columns.insert(edge.dependent, edge.referenced);
            }
            if edge.kind == Normal && edge.dependent.class_id == Trigger::DEF.oid {
                trigger_references.entry(edge.dependent).or_default().push(edge.referenced);
            } else if edge.kind == Auto && edge.dependent.class_id == Trigger::DEF.oid {
                trigger_relations.entry(edge.dependent).or_default().push(edge.referenced);
            } else {
                ensure(edges.insert(edge))?;
            }
        }
        for cast in self.all::<Cast>()?.into_iter().filter(|c| c.oid >= Oid(FIRST)) {
            self.require::<TypeDefinition>(cast.castsource)?;
            self.require::<TypeDefinition>(cast.casttarget)?;
            ensure(cast.compatible_io(self)? || cast.compatible_binary(self)? || cast.validate_function(self, &self.require::<Proc>(cast.castfunc)?).is_ok())?;
            for referenced in cast.references() {
                ensure(edges.remove(&DependencyEdge {
                    dependent: cast.address(), referenced, kind: DependencyKind::Normal,
                }))?;
            }
        }
        self.verify_extensions(&mut edges)?;
        self.verify_operator_classes(&mut edges)?;
        for wrapper in self.all::<ForeignDataWrapper>()? {
            check_name(&wrapper.fdwname)?;
            self.verify_owner(&wrapper)?;
        }
        for server in self.all::<ForeignServer>()? {
            check_name(&server.srvname)?;
            self.verify_owner(&server)?;
            self.require::<ForeignDataWrapper>(server.srvfdw)?;
            ensure(edges.remove(&DependencyEdge {
                dependent: Address::whole(ForeignServer::DEF.oid, server.oid),
                referenced: Address::whole(ForeignDataWrapper::DEF.oid, server.srvfdw),
                kind: Normal,
            }))?;
        }
        self.verify_members(&mut edges)?;
        let edge = |dependent, referenced, kind| DependencyEdge {
            dependent,
            referenced,
            kind,
        };
        for row in self.all::<Language>()? {
            self.verify_acl(&row)?;
        }
        for row in self.all::<LargeObjectMetadata>()? {
            self.verify_owner(&row)?;
            self.verify_acl(&row)?;
        }
        for page in self.all::<LargeObject>()? {
            self.require::<LargeObjectMetadata>(page.loid)?;
            ensure(page._key == ((i64::from(page.loid) << 32) | page.pageno))?;
        }
        for row in self.all::<DefaultAcl>()? {
            self.verify_owner(&row)?;
            self.verify_acl(&row)?;
            ensure(row.defaclacl.is_some())?;
            let kind = row.kind()?;
            if row.defaclnamespace != Oid::INVALID {
                ensure(!matches!(kind, AclKind::Schema | AclKind::LargeObject))?;
                self.require::<Namespace>(row.defaclnamespace)?;
                ensure(edges.remove(&edge(Address::whole(DefaultAcl::DEF.oid, row.oid),
                    Address::namespace(row.defaclnamespace), Auto)))?;
            }
        }
        let classes: BTreeMap<_, _> = self
            .all::<Class>()?
            .into_iter()
            .map(|c| (c.oid, c))
            .collect();
        for row in self.all::<Statistics>()? {
            self.verify_owner(&row)?;
            self.require::<Namespace>(row.stxnamespace)?;
            ensure(matches!(self.require::<Class>(row.stxrelid)?.relkind.as_str(), "r" | "p" | "f"))?;
            for dependency in row.dependencies(row.validate(self)?)? {
                ensure(edges.remove(&dependency))?;
            }
        }
        for stats in self.all::<Statistic>()? {
            let attr = self.require::<Attribute>(stats._key)?;
            ensure(attr.attrelid == stats.starelid && attr.attnum == stats.staattnum
                && attr.attisdropped == 0
                && stats.stainherit == i64::from(self.require::<Class>(attr.attrelid)?.relkind == "p")
                && (0.0..=1.0).contains(&stats.stanullfrac.value())
                && stats.stadistinct.value() >= -1.0 && stats.stawidth >= 0)?;
        }
        for data in self.all::<StatisticsData>()? {
            data.validate(self)?;
        }
        for row in self.all::<Description>()? {
            ensure(!row.description.is_empty())?;
            let address = if row.classoid == Constraint::DEF.oid {
                ensure(row.objsubid == 0 && self.get::<Constraint>(row.objoid)?.is_some())?;
                Address::constraint(row.objoid)
            } else if row.classoid == Trigger::DEF.oid && row.objsubid == 0 {
                let trigger = self.require::<Trigger>(row.objoid)?;
                Address::whole(Trigger::DEF.oid, trigger.oid)
            } else if row.classoid == Proc::DEF.oid && row.objsubid == 0 {
                let routine = self.require::<Proc>(row.objoid)?;
                ensure(routine.prokind == sql_types::postgres::routines::ProcedureKind::Aggregate)?;
                self.require::<Aggregate>(routine.oid)?;
                Address::procedure(routine.oid)
            } else if row.classoid == TypeDefinition::DEF.oid && row.objsubid == 0 {
                ensure(self.require::<TypeDefinition>(row.objoid)?.typtype == "d")?;
                Address::row_type(row.objoid)
            } else if row.classoid == Statistics::DEF.oid && row.objsubid == 0 {
                self.require::<Statistics>(row.objoid)?.address()
            } else {
                ensure(row.classoid == Class::DEF.oid && classes.contains_key(&row.objoid))?;
                if row.objsubid == 0 {
                    Address::relation(row.objoid)
                } else {
                    let column = Address::column(row.objoid,row.objsubid)?;
                    ensure(self.require::<Attribute>(column.description_key())?.attisdropped == 0)?;
                    column
                }
            };
            ensure(row._key == address.description_key())?;
        }
        let mut sequences: BTreeSet<_> = self.all::<Sequence>()?.into_iter().map(|s| s.seqrelid).collect();
        let mut required = BTreeMap::new();
        let mut partition_parents = BTreeMap::new();
        let mut ordinary = BTreeMap::<Oid, Vec<Oid>>::new();
        let mut inherited_columns = BTreeMap::<(Oid, String), i64>::new();
        let mut inherited_checks = BTreeMap::<(Oid, String), i64>::new();
        let mut inherited_required = BTreeMap::<(Oid, String), i64>::new();
        let mut detaching = BTreeSet::new();
        let mut partition_links = 0;
        for link in self.all::<Inheritance>()? {
            let child = classes.get(&link.inhrelid).ok_or(Error::InvalidCatalog)?;
            let parent = classes.get(&link.inhparent).ok_or(Error::InvalidCatalog)?;
            ensure(link._key == Inheritance::key(child.oid,link.inhseqno.try_into()?))?;
            if link.inhdetachpending != 0 {
                ensure(link.inhdetachpending == 1 && child.relispartition == 1
                    && parent.relkind == "p" && detaching.insert(parent.oid)
                    && self.require::<Partitioned>(parent.oid)?.partdefid == Oid::INVALID)?;
            }
            if child.relispartition != 0 {
                ensure(link.inhseqno == 1)?;
                partition_links += 1;
                continue;
            }
            let parents = ordinary.entry(child.oid).or_default();
            ensure(child.relkind == "r" && parent.relkind == "r" && parent.relhassubclass == 1
                && link.inhseqno > 0 && !parents.contains(&parent.oid)
                && edges.remove(&edge(Address::relation(child.oid),Address::relation(parent.oid),Normal)))?;
            parents.push(parent.oid);
            for attr in self.attributes(parent.oid)?.into_iter().filter(|a|a.attisdropped == 0) {
                *inherited_columns.entry((child.oid,attr.attname)).or_default() += 1;
            }
            for c in self.children::<Constraint>(Oid(2665),parent.oid)? {
                if c.contype == "n" && c.connoinherit == 0 {
                    *inherited_required.entry((child.oid, self.required_column(&c)?.attname)).or_default() += 1;
                }
                if c.contype == "c" && c.connoinherit == 0 {
                    *inherited_checks.entry((child.oid,c.conname)).or_default() += 1;
                }
            }
        }
        let mut parent_required: BTreeMap<Oid, BTreeSet<String>> = BTreeMap::new();
        let mut defaults = BTreeSet::new();
        let mut primary = BTreeMap::new();
        let mut indexes = BTreeSet::new();
        let mut attributes = 0;
        let mut views = 0;
        let mut toast = BTreeMap::new();
        let first = Oid(FIRST);
        // Bootstrap verifies every seeded tuple. Limit the inventory exception
        // to the exact built-in TOAST relations and their paired indexes.
        let shared_toast: Vec<_> = TABLES.iter()
            .filter_map(|d| edit::toast::Toast::shared_oids(d.oid)).collect();
        for owner in classes.values().filter(|class| class.reltoastrelid != Oid::INVALID) {
            if owner.oid < first {
                ensure(edit::toast::Toast::shared_oids(owner.oid).is_some_and(|(oid, _)| oid == owner.reltoastrelid))?;
            } else {
                ensure(matches!(owner.relkind.as_str(), "r" | "m") && toast.insert(owner.reltoastrelid, owner).is_none())?;
            }
        }
        for c in classes.values() {
            attributes += usize::try_from(c.relnatts)?;
            for mut attr in c.system_attributes() {
                attributes += 1;
                if c.oid >= first {
                    let stored = self.require::<Attribute>(attr._key)?;
                    attr.attacl.clone_from(&stored.attacl);
                    ensure(stored == attr)?;
                    self.verify_column_grants(c, &stored)?;
                }
            }
            let has_rules = matches!(c.relkind.as_str(), "v" | "m")
                || !self.children::<Rewrite>(Oid(2693), c.oid)?.is_empty();
            ensure(c.relhasrules == i64::from(has_rules))?;
            ensure(c.relispopulated == 1 || (c.relkind == "m" && c.relispopulated == 0))?;
            if c.oid < first {
                ensure(TABLES.iter().any(|d| d.includes(c.oid)) || SystemView::from_oid(c.oid).is_some()
                    || shared_toast.iter().any(|&(table, index)| c.oid == table || c.oid == index))?;
                continue;
            }
            self.verify_acl(c)?;
            if let Some(edge) = c.owner_dependency(Oid(self.db.0)) {
                ensure(self.require::<SharedDependency>(edge._key)? == edge)?;
            }
            ensure(
                self.get::<Role>(c.relowner)?.is_some()
                    && c.relisshared == 0
                    && (c.relnamespace == edit::toast::NAMESPACE
                        || temporary_schema(&self.require::<Namespace>(c.relnamespace)?.nspname)
                            == (c.relpersistence == "t"))
                    && (c.relpersistence == "p"
                        || c.relpersistence == "t"
                        || (c.relpersistence == "u" && matches!(c.relkind.as_str(), "r" | "i" | "S" | "t")))
                    && (matches!(c.relkind.as_str(), "i" | "I")
                        || c.relispartition == i64::from(c.relpartbound.is_some())),
            )?;
            if matches!(c.relkind.as_str(), "i" | "I") {
                crate::IndexAccess::from_oid(c.relam)?;
                ensure(c.relpartbound.is_none()
                    && (c.relkind != "I" || c.relfilenode.0 == 0))?;
                ensure(c.reltype == Oid::INVALID && c.relnatts >= 1 && indexes.insert(c.oid))?;
                continue;
            }
            let relation = Address::relation(c.oid);
            if c.relkind == "t" {
                let owner = toast.remove(&c.oid).ok_or(Error::InvalidCatalog)?;
                let entries = self.children::<IndexEntry>(Oid(2678), c.oid)?;
                let [entry] = entries.as_slice() else { return Err(Error::InvalidCatalog) };
                let expected = edit::toast::Toast::new(owner, entry.indexrelid);
                ensure(*c == expected.table && *entry == expected.entry
                    && classes.get(&entry.indexrelid) == Some(&expected.index))?;
                for class in [&expected.table, &expected.index] {
                    ensure(self.attributes(class.oid)? == edit::toast::Toast::fields(class))?;
                }
                ensure(edges.remove(&edge(relation, Address::relation(owner.oid), Internal)))?;
                for n in 1..=2 {
                    ensure(edges.remove(&edge(Address::relation(entry.indexrelid), Address::column(c.oid, n)?, DependencyKind::Auto)))?;
                }
                continue;
            }
            ensure(c.relnamespace != edit::toast::NAMESPACE)?;
            ensure(edges.remove(&edge(c.declared_address(), Address::namespace(c.relnamespace), Normal)))?;
            if c.relkind == "S" {
                let sequence = self.require::<Sequence>(c.oid)?;
                let position = self.snapshot.sequence_position(c.sequence_key(self.db)?)?
                    .ok_or(Error::InvalidCatalog)?;
                ensure(sequence.accepts_position(position))?;
                let mut owned = false;
                for dep in self.outgoing(relation)?.iter().filter(|d| d.deptype == "a") {
                    let dep = dep.edge()?;
                    let column = dep.referenced;
                    ensure(!owned && column == Address::column(column.object_id, column.sub_id.into())?
                        && classes.get(&column.object_id).is_some_and(|t| t.relnamespace == c.relnamespace
                            && matches!(t.relkind.as_str(), "r" | "p"))
                        && self.require::<Attribute>((i64::from(column.object_id) << 16) | i64::from(column.sub_id))?.attisdropped == 0
                        && edges.remove(&dep))?;
                    owned = true;
                }
                use sql_types::{postgres::Oid, IntegerWidth};
                let width = match Oid::as_builtin(sequence.seqtypid) {
                    Some(Oid::INT2) => IntegerWidth::I16,
                    Some(Oid::INT4) => IntegerWidth::I32,
                    Some(Oid::INT8) => IntegerWidth::I64,
                    _ => return Err(Error::InvalidCatalog),
                };
                ensure(sequences.remove(&c.oid) && sequence.seqcache > 0
                    && (sequence._reset_called == 0 || (c.relpersistence == "u" && sequence._reset_called == 1))
                    && sequence.specification().valid(catalog_types::column_history::ColumnKind::Signed(width))
                    && c.reltype == Oid::INVALID && c.relnatts == 3 && self.attributes(c.oid)? == sequence.attributes()?)?;
                continue;
            }
            ensure(matches!(c.relkind.as_str(), "r" | "m" | "p" | "f" | "v" | "c") && c.reltype >= first)?;
            let row = self.require::<TypeDefinition>(c.reltype)?;
            let mut expected = c.row_type();
            expected.typarray = row.typarray;
            self.verify_acl(&row)?;
            expected.typacl.clone_from(&row.typacl);
            ensure(row == expected && row.typarray >= first)?;
            ensure(edges.remove(&c.row_type_dependency()))?;
            if c.reloftype != Oid::INVALID {
                let ty = self.require::<TypeDefinition>(c.reloftype)?;
                let owner = self.require::<Class>(ty.typrelid)?;
                ensure(owner.reltype == ty.oid && self.inheritance_links(c.oid)?.is_empty())?;
                self.validate_table_type(c, &owner)?;
                ensure(edges.remove(&edge(relation, Address::row_type(ty.oid), Normal)))?;
            }
            if c.relkind == "c" {
                ensure(c.relfilenode.0 == 0 && c.relhasindex == 0)?;
                let attrs = self.attributes(c.oid)?;
                ensure(attrs.len() == c.relnatts as usize)?;
                for attr in attrs {
                    if attr.attisdropped != 0 {
                        continue;
                    }
                    ensure(attr.attnotnull == 0 && attr.atthasdef == 0)?;
                    self.require::<TypeDefinition>(attr.atttypid)?;
                    // Attribute writes record every non-builtin type, including
                    // predefined domains with OIDs below the user allocator.
                    if !attr.atttypid.is_builtin() {
                        ensure(edges.remove(&edge(
                            Address::column(c.oid, attr.attnum)?,
                            Address::row_type(attr.atttypid),
                            Normal,
                        )))?;
                    }
                }
                continue;
            }
            if matches!(c.relkind.as_str(), "v" | "m") {
                views += 1;
                let (query, dependencies) = self.view_definition(c)?;
                for dependency in dependencies {
                    ensure(edges.remove(&dependency))?;
                }
                ensure(query.projection.len() == usize::try_from(c.relnatts)?)?;
                if c.relkind == "v" {
                    ensure(c.relfilenode.0 == 0 && c.relhasindex == 0)?;
                    let attrs = self.attributes(c.oid)?;
                    ensure(attrs.len() == query.projection.len())?;
                    for (i, target) in query.projection.iter().enumerate() {
                        // ALTER VIEW RENAME COLUMN changes pg_attribute, not the SELECT target.
                        let mut expected = Attribute::view_output(c.oid, i, target)?;
                        check_name(&attrs[i].attname)?;
                        expected.attname.clone_from(&attrs[i].attname);
                        expected.attacl.clone_from(&attrs[i].attacl);
                        self.verify_column_grants(c, &attrs[i])?;
                        if attrs[i].atthasdef != 0 {
                            expected.atthasdef = 1;
                            ensure(defaults.insert((c.oid, expected.attnum)))?;
                        }
                        ensure(attrs[i] == expected)?;
                    }
                    continue;
                }
            }
            if c.relkind == "f" {
                ensure(c.relfilenode.0 == 0 && c.relhasindex == 0 && c.relam == Oid::INVALID)?;
                let foreign = self.require::<ForeignTable>(c.oid)?;
                self.require::<ForeignServer>(foreign.ftserver)?;
                ensure(edges.remove(&edge(relation, Address::whole(ForeignServer::DEF.oid, foreign.ftserver), Normal)))?;
            }
            let schema = self.column_schema(c)?;
            if c.stores_rowid(&schema) {
                attributes += 1;
                let mut expected = Attribute::rowid(c.oid);
                let stored = self.require::<Attribute>(expected._key)?;
                expected.attacl.clone_from(&stored.attacl);
                ensure(stored == expected)?;
                self.verify_column_grants(c, &stored)?;
            }
            if c.relkind == "p" {
                ensure(c.relfilenode.0 == 0)?;
                let map = self.partition_map(c, &schema)?;
                let partition = self.require::<Partitioned>(c.oid)?;
                let classes = partition.partclass.split_ascii_whitespace()
                    .map(|s| s.parse().map(Oid).map_err(|_| Error::InvalidCatalog))
                    .collect::<Result<BTreeSet<_>>>()?;
                for class in classes.into_iter().filter(|id| *id >= first) {
                    ensure(edges.remove(&edge(relation, Address::opclass(class), Normal)))?;
                }
                if let Some(data) = partition.partexprs {
                    let (_, mut refs) = crate::expression::load_expressions(&self.resolver(), c.oid, &data)?;
                    refs.relations.remove(&c.oid);
                    for dependency in DependencyEdge::references(relation, &refs, None)? {
                        ensure(edges.remove(&dependency))?;
                    }
                }
                // Routing uses compact live slots. Dependencies use stable
                // attnums, including gaps left by dropped attributes.
                let mut actual = key_columns.remove(&c.oid).unwrap_or_default();
                actual.sort_unstable();
                let mut slots = map.slots.iter().copied().peekable();
                let mut expected = Vec::new();
                let mut number = 0;
                let mut slot = 0;
                for col in &schema.columns {
                    number += i32::from(col.definition.visible);
                    if col.lifetime.contains(schema.generation) {
                        while slots.next_if_eq(&slot).is_some() {
                            ensure(col.definition.visible)?;
                            expected.push(number);
                        }
                        slot += 1;
                    }
                }
                ensure(slots.next().is_none() && actual == expected)?;
                self.partition_parents(c)?;
            }
            if c.relispartition != 0 {
                let link = self.partition_link(c.oid)?;
                partition_parents.insert(c.oid, link.inhparent);
                let parent = classes.get(&link.inhparent).ok_or(Error::InvalidCatalog)?;
                ensure(parent.relkind == "p")?;
                crate::partition::AttributeMap::validate(&self.column_schema(parent)?, &schema, &parent.relname, &c.relname)
                    .map_err(|_| Error::InvalidCatalog)?;
                ensure(edges.remove(&edge(relation, Address::relation(parent.oid), Auto)))?;
            }
            let mut key_count = 0;
            for (i, column) in schema
                .columns
                .iter()
                .filter(|c| c.definition.visible)
                .enumerate()
            {
                let stored = self.require::<Attribute>((i64::from(c.oid) << 16) | i64::try_from(i + 1)?)?;
                self.verify_column_grants(c, &stored)?;
                let a = Attribute::table_column(c, i + 1, column, Some(&stored))?;
                ensure(stored == a)?;
                if a.attisdropped != 0 {
                    continue;
                }
                if c.relispartition == 0 {
                    let count = inherited_columns.remove(&(c.oid,a.attname.clone())).unwrap_or_default();
                    ensure(a.attinhcount == count && (count > 0 || a.attislocal == 1))?;
                }
                if let Some(identity) = &column.definition.identity {
                    let owner = Address::column(c.oid, a.attnum)?;
                    ensure(classes.get(&identity.sequence).is_some_and(|s| s.relkind == "S")
                        && (c.relispartition != 0 || edges.remove(&edge(Address::relation(identity.sequence), owner, Internal))))?;
                }
                if !a.atttypid.is_builtin() {
                    ensure(edges.remove(&edge(
                        Address::column(c.oid, a.attnum)?,
                        Address::row_type(a.atttypid),
                        Normal,
                    )))?;
                }
                if a.attnotnull != 0 {
                    if c.relkind == "p" {
                        parent_required.entry(c.oid).or_default().insert(a.attname.clone());
                    }
                    required.insert((c.oid, a.attnum), a.attname);
                }
                if a.atthasdef != 0 {
                    defaults.insert((c.oid, a.attnum));
                }
                if a._key_position != 0 {
                    key_count += 1;
                    ensure(a._key_position > 0 && a.attnotnull == 1)?;
                    ensure(primary.insert((c.oid, a._key_position), a.attnum).is_none())?;
                }
            }
            ensure(
                c.relhasindex == i64::from(key_count > 0 || !self.index_entries(c.oid)?.is_empty()),
            )?;
        }
        ensure(classes.values().filter(|c| c.relkind == "f").count() == self.all::<ForeignTable>()?.len())?;
        ensure(
            classes.values().filter(|c| c.relkind == "p").count()
                == self.all::<Partitioned>()?.len(),
        )?;
        ensure(
            classes.values().filter(|c| c.relispartition != 0).count()
                == partition_links && inherited_columns.is_empty(),
        )?;
        let stored = self.all::<Attribute>()?;
        ensure(toast.is_empty() && attributes == stored.len())?;
        for attr in stored {
            if let Some(target) = attr.attstattarget {
                ensure((0..=10000).contains(&target) && attr.attnum > 0 && attr.attisdropped == 0)?;
            }
        }
        let mut inserts = BTreeSet::new();
        let rules = self.all::<Rewrite>()?;
        for rule in rules.iter().filter(|r| r.ev_type != "1") {
            ensure(rule.oid >= first && inserts.insert((rule.ev_class, &rule.rulename)))?;
            let owner = self.require::<Class>(rule.ev_class)?;
            if rule.ev_action.starts_with("STMT ") {
                ensure(owner.relkind == "r" && owner.relhasrules != 0)?;
                let (_, deps) = crate::rule::StoredStatementRule::load(self, rule)?;
                for dep in deps { ensure(edges.remove(&dep))?; }
                continue;
            }
            if rule.ev_action.starts_with("VIEW ") {
                let (action, deps) = crate::rule::StoredViewRule::load(self, rule)?;
                ensure(owner.relkind == (if action.target == owner.oid { "r" } else { "v" }) && owner.relhasrules != 0)?;
                for dep in deps { ensure(edges.remove(&dep))?; }
                continue;
            }
            if rule.ev_action.starts_with("ROW ") {
                ensure(owner.relkind == "r" && owner.relhasrules != 0)?;
                let (_, deps) = crate::rule::StoredRowRule::load(self, rule)?;
                for dep in deps { ensure(edges.remove(&dep))?; }
                continue;
            }
            let action = crate::rule::InsertAction::decode(rule)?;
            let mut refs = query::codec::References::default();
            if owner.relkind == "v" {
                ensure(action.values.is_none() || rule.ev_type == "2")?;
                action.project(self, rule.ev_class)?;
            } else {
                ensure(matches!(owner.relkind.as_str(), "r" | "p")
                    && rule.ev_type == "3" && action.target == owner.oid)?;
                if let Some(data) = &action.values {
                    let (values, dependencies) = crate::expression::load_expressions(&self.resolver(), owner.oid, data)?;
                    ensure(values.len() == action.attributes.len())?;
                    refs = dependencies;
                }
            }
            for dep in action.dependencies(rule, &refs)? {
                ensure(edges.remove(&dep))?;
            }
        }
        ensure(views + inserts.len() == rules.len())?;
        for entry in self.all::<PublicationRelation>()? {
            let address = Address::whole(PublicationRelation::DEF.oid, entry.oid);
            self.require::<Publication>(entry.prpubid)?;
            let table = classes.get(&entry.prrelid).ok_or(Error::InvalidCatalog)?;
            ensure(matches!(table.relkind.as_str(), "r" | "p") && table.relpersistence == "p")?;
            ensure(edges.remove(&edge(address, Address::whole(Publication::DEF.oid, entry.prpubid), Auto)))?;
            ensure(edges.remove(&edge(address, Address::relation(entry.prrelid), Auto)))?;
            if let Some(columns) = entry.prattrs {
                let mut last = 0;
                for number in columns.split_ascii_whitespace() {
                    let attnum: i64 = number.parse().map_err(|_| Error::InvalidCatalog)?;
                    ensure(attnum > last && attnum <= i64::from(i16::MAX))?;
                    let attr = self.require::<Attribute>((i64::from(entry.prrelid) << 16) | attnum)?;
                    ensure(attr.attisdropped == 0)?;
                    ensure(edges.remove(&edge(address, Address::column(entry.prrelid, attnum)?, Normal)))?;
                    last = attnum;
                }
                ensure(last > 0)?;
            }
        }
        for entry in self.all::<PublicationNamespace>()? {
            let address = Address::whole(PublicationNamespace::DEF.oid, entry.oid);
            self.require::<Publication>(entry.pnpubid)?;
            self.require::<Namespace>(entry.pnnspid)?;
            ensure(edges.remove(&edge(address, Address::whole(Publication::DEF.oid, entry.pnpubid), Auto)))?;
            ensure(edges.remove(&edge(address, Address::namespace(entry.pnnspid), Auto)))?;
        }
        for p in self.all::<Policy>()? {
            let address = Address::whole(Policy::DEF.oid, p.oid);
            let owner = Address::relation(p.polrelid);
            ensure(classes.contains_key(&p.polrelid) && match p.polcmd.as_str() {
                "*" | "w" => true,
                "r" | "d" => p.polwithcheck.is_empty(),
                "a" => p.polqual.is_empty(),
                _ => false,
            } && matches!(p.polpermissive, 0 | 1)
                && edges.remove(&edge(address, owner, Auto)))?;
            let mut references = BTreeSet::new();
            for text in [&p.polqual, &p.polwithcheck] {
                if text.is_empty() { continue; }
                let refs = if query::codec::is_query_definition(text.as_bytes()) {
                    let (query, refs) = query::codec::decode_definition(text.as_bytes(), &self.resolver())
                        .map_err(|_| Error::InvalidCatalog)?;
                    ensure(text == &p.polwithcheck && query.relations.len() == 1 && !query.filter.is_empty())?;
                    refs
                } else {
                    let (exprs, refs) = query::codec::decode_expressions(p.polrelid, text.as_bytes(), &self.resolver())
                        .map_err(|_| Error::InvalidCatalog)?;
                    ensure(exprs.len() == 1)?;
                    refs
                };
                for dep in DependencyEdge::references(address, &refs, Some(p.polrelid))? {
                    references.insert(dep.referenced);
                }
            }
            for reference in references {
                if reference != owner {
                    ensure(edges.remove(&edge(address, reference, Normal)))?;
                }
            }
        }
        for t in self.all::<Trigger>()? {
            ensure(!t.tgname.is_empty()
                && sql_types::postgres::TriggerMode::from_code(&t.tgenabled).is_some())?;
            let address = Address::whole(Trigger::DEF.oid, t.oid);
            let table = classes.get(&t.tgrelid).ok_or(Error::InvalidCatalog)?;
            if t.tgisinternal != 0 {
                let key = self.require::<Constraint>(t.tgconstraint)?;
                ensure(table.relhastriggers == 1 && (key.contype == "f"
                    || (matches!(key.contype.as_str(), "p" | "u" | "x")
                        && key.condeferrable != 0 && t.tgfoid == Trigger::UNIQUE_RECHECK)))?;
                ensure(edges.remove(&edge(address, Address::constraint(t.tgconstraint), Internal)))?;
                if t.tgparentid != Oid::INVALID && edges.remove(&edge(address,
                    Address::whole(Trigger::DEF.oid, t.tgparentid), DependencyKind::PartitionPrimary)) {
                    ensure(edges.remove(&edge(address, Address::relation(t.tgrelid), DependencyKind::PartitionSecondary)))?;
                }
                continue;
            }
            ensure(table.relhastriggers == 1
                && (if t.tgtype & 64 != 0 {
                    table.relkind == "v" && t.tgtype & 3 == 1 && t.tgattr.is_empty()
                        && t.tgqual.is_none() && t.tgconstraint == Oid::INVALID
                } else { matches!(table.relkind.as_str(), "r" | "p")
                    || (table.relkind == "v" && t.tgtype & 33 == 0) })
                && (4..=63).contains(&(t.tgtype & !64)) && t.tgtype & 33 != 33
                && t.tgnargs == t.tgargs.iter().filter(|&&b| b == 0).count() as i64
                && (t.tgargs.is_empty() || t.tgargs.last() == Some(&0)))?;
            if t.tgconstraint != Oid::INVALID {
                let constraint = self.require::<Constraint>(t.tgconstraint)?;
                ensure(constraint.contype == "t" && constraint.conrelid == t.tgrelid
                    && constraint.condeferrable == t.tgdeferrable && constraint.condeferred == t.tginitdeferred
                    && edges.remove(&edge(address, Address::constraint(t.tgconstraint), Internal)))?;
            }
            if t.tgparentid != Oid::INVALID {
                let parent = self.require::<Trigger>(t.tgparentid)?;
                ensure(table.relispartition != 0 && t.tgtype & 1 != 0
                    && self.partition_link(t.tgrelid)?.inhparent == parent.tgrelid
                    && parent.tgname == t.tgname
                    && (parent.tgtype & 1 == 0 || (parent.tgfoid == t.tgfoid && parent.tgtype == t.tgtype
                        && parent.tgconstrrelid == t.tgconstrrelid))
                    && edges.remove(&edge(address, Address::whole(Trigger::DEF.oid, t.tgparentid), DependencyKind::PartitionPrimary))
                    && edges.remove(&edge(address, Address::relation(t.tgrelid), DependencyKind::PartitionSecondary)))?;
            }
            self.require::<Proc>(t.tgfoid)?.trigger_program()?;
            // FROM can refer to the target itself, yielding two auto edges.
            let mut relations = trigger_relations.remove(&address).unwrap_or_default();
            let mut expected = vec![Address::relation(t.tgrelid)];
            if t.tgconstrrelid != Oid::INVALID {
                ensure(t.tgconstraint != Oid::INVALID && classes.contains_key(&t.tgconstrrelid))?;
                expected.push(Address::relation(t.tgconstrrelid));
            }
            relations.sort_unstable();
            expected.sort_unstable();
            ensure(relations == expected)?;
            let mut references = trigger_references.remove(&address).unwrap_or_default();
            references.sort_unstable();
            ensure(references == t.normal_dependencies(self)?)?;
        }
        ensure(trigger_references.is_empty() && trigger_relations.is_empty())?;
        for p in self.all::<Proc>()? {
            self.verify_acl(&p)?;
            if !p.user_defined() {
                continue;
            }
            self.verify_owner(&p)?;
            self.require::<Namespace>(p.pronamespace)?;
            ensure(edges.remove(&edge(Address::procedure(p.oid), Address::namespace(p.pronamespace), Normal)))?;
            if let Some((id, _, _)) = p.base_io() {
                ensure(self.require::<TypeDefinition>(id)?.is_base_definition()
                    && edges.remove(&edge(Address::procedure(p.oid), Address::row_type(id), Normal)))?;
            } else if p.prorettype == sql_types::postgres::Oid::TRIGGER {
                p.trigger_program()?;
            } else {
                let address = Address::procedure(p.oid);
                let refs = if p.prokind == sql_types::postgres::routines::ProcedureKind::Aggregate {
                    self.require::<Aggregate>(p.oid)?.references(&p)?
                } else {
                    self.resolver().function_definition(p)?.1
                };
                for dependency in DependencyEdge::references(address, &refs, None)? {
                    ensure(edges.remove(&dependency))?;
                }
            }
        }
        let mut creation = BTreeMap::<Oid, BTreeSet<i64>>::new();
        for label in self.all::<EnumMember>()? {
            ensure(label._created > 0 && creation.entry(label.enumtypid).or_default().insert(label._created))?;
            let position = label.enumsortorder.value();
            ensure(label.oid >= first && label.enumlabel.len() <= 63
                && position.is_finite()
                && self.require::<TypeDefinition>(label.enumtypid)?.typtype == "e")?;
        }
        for positions in creation.values() {
            ensure(positions.last().copied() == Some(positions.len().try_into()?))?;
        }
        for range in self.all::<RangeDefinition>()? {
            let main = self.require::<TypeDefinition>(range.rngtypid)?;
            let multi = self.require::<TypeDefinition>(range.rngmultitypid)?;
            let base = self.require::<TypeDefinition>(range.rngsubtype)?;
            let class = self.require::<OperatorClass>(range.rngsubopc)?;
            ensure(main.typtype == "r" && multi.typtype == "m" && multi.typacl.is_none() && main.typowner == multi.typowner)?;
            let input = if base.typtype == "d" {
                self.resolver().domain_type(base.oid)?.ok_or(Error::InvalidCatalog)?.base_type().oid()
            } else if base.typtype == "c" {
                Oid::RECORD
            } else {
                base.oid
            };
            ensure(class.opcmethod == crate::opclass::BTREE && class.accepts(input))?;
            ensure((range.rngcollation == Oid::INVALID) == (base.typcollation == Oid::INVALID))?;
            if range.rngcollation != Oid::INVALID {
                self.require::<Collation>(range.rngcollation)?;
            }
            for routine in [range.rngconstruct2, range.rngconstruct3, range.rngmltconstruct0,
                range.rngmltconstruct1, range.rngmltconstruct2, range.rngcanonical] {
                ensure(routine == Oid::INVALID)?;
            }
            if range.rngsubdiff != Oid::INVALID {
                let proc = self.require::<Proc>(range.rngsubdiff)?;
                ensure(proc.prorettype == Oid::FLOAT8
                    && proc.proargtypes == format!("{} {}", base.oid, base.oid))?;
                if proc.oid >= first {
                    ensure(edges.remove(&edge(Address::row_type(main.oid), Address::procedure(proc.oid), Normal)))?;
                }
            }
            if base.oid >= first {
                ensure(edges.remove(&edge(Address::row_type(main.oid), Address::row_type(base.oid), Normal)))?;
            }
            if class.oid >= first {
                ensure(edges.remove(&edge(Address::row_type(main.oid), Address::opclass(class.oid), Normal)))?;
            }
            if main.oid >= first {
                ensure(edges.remove(&edge(Address::row_type(multi.oid), Address::row_type(main.oid), Internal)))?;
            } else {
                ensure(main.oid.range_family().is_some_and(|f| f.range == main.oid &&
                    f.multi == multi.oid && f.subtype == base.oid && f.opclass == class.oid))?;
            }
        }
        for ty in self.all::<TypeDefinition>()?.into_iter().filter(|t| t.oid >= first) {
            if ty.typelem != Oid::INVALID {
                let element = self.require::<TypeDefinition>(ty.typelem)?;
                ensure(element.oid >= first && element.typarray == ty.oid
                    && ty == element.array_row(ty.typname.clone()))?;
                ensure(edges.remove(&edge(
                    Address::row_type(ty.oid), Address::row_type(ty.typelem), Internal,
                )))?;
                continue;
            }
            ensure(ty.typarray >= first && self.require::<TypeDefinition>(ty.typarray)?.typelem == ty.oid)?;
            if ty.is_base_definition() {
                self.verify_owner(&ty)?;
                self.verify_acl(&ty)?;
                self.require::<Namespace>(ty.typnamespace)?;
                let address = Address::row_type(ty.oid);
                ensure(edges.remove(&edge(address, Address::namespace(ty.typnamespace), Normal)))?;
                if ty.typisdefined == 1 {
                    let base = self.require::<TypeDefinition>(self.base_storage(&ty)?)?;
                    if base.oid == Oid::BYTEA {
                        ensure((1..=i64::from(i16::MAX)).contains(&ty.typlen)
                            && matches!(ty.typalign.as_str(), "c" | "s" | "i" | "d"))?;
                    } else {
                        ensure(ty.typlen == base.typlen)?;
                    }
                    ensure(ty.typcollation == Oid::INVALID || ty.typcollation == base.typcollation)?;
                    for proc in [ty.typinput, ty.typoutput] {
                        ensure(edges.remove(&edge(address, Address::procedure(proc), Normal)))?;
                    }
                } else {
                    ensure(ty.typisdefined == 0 && ty.typinput == Oid::INVALID && ty.typoutput == Oid::INVALID)?;
                }
                continue;
            }
            if matches!(ty.typtype.as_str(), "e" | "r" | "m") {
                self.require::<Namespace>(ty.typnamespace)?;
                let mut expected = if ty.typtype == "e" {
                    TypeDefinition::enumeration(ty.oid, &ty.typname, ty.typnamespace)
                } else {
                    let multi = ty.typtype == "m";
                    if multi {
                        let key = i64::from(ty.oid).to_be_bytes();
                        ensure(self.lookup::<RangeDefinition>(Oid(2228), &key)?.is_some_and(|r| r.rngmultitypid == ty.oid))?;
                    } else {
                        self.require::<RangeDefinition>(ty.oid)?;
                    }
                    TypeDefinition::range(ty.oid, &ty.typname, ty.typnamespace, ty.typowner, multi)
                };
                self.verify_owner(&ty)?;
                self.verify_acl(&ty)?;
                expected.typacl.clone_from(&ty.typacl);
                expected.typowner = ty.typowner;
                expected.typarray = ty.typarray;
                ensure(ty == expected && edges.remove(&edge(
                    Address::row_type(ty.oid), Address::namespace(ty.typnamespace), Normal,
                )))?;
                continue;
            }
            if ty.typtype == "d" {
                let base = self.require::<TypeDefinition>(ty.typbasetype)?;
                self.require::<Namespace>(ty.typnamespace)?;
                let mut expected = base.domain(ty.oid, &ty.typname, ty.typnamespace, ty.typtypmod);
                expected.typnotnull = self.children::<Constraint>(Oid(2666), ty.oid)?
                    .iter().any(|c| c.contype == "n").into();
                self.verify_owner(&ty)?;
                self.verify_acl(&ty)?;
                expected.typacl.clone_from(&ty.typacl);
                expected.typowner = ty.typowner;
                expected.typarray = ty.typarray;
                let declared = self.resolver().domain_type(ty.oid)?.ok_or(Error::InvalidCatalog)?;
                let mut refs = query::codec::References::default();
                if let Some(node) = &ty.typdefaultbin {
                    let (expr, uses) = query::codec::decode_default_definition(node.as_bytes(), &self.resolver())
                        .map_err(|_| Error::InvalidCatalog)?;
                    ensure(expr.sql_type().is_some_and(|t| t.oid() == declared.base_type().oid())
                        && ty.typdefault.as_ref().is_some_and(|s| !s.is_empty()))?;
                    refs = uses;
                    // typdefault is the creation-time display text. Object
                    // renames can change the deparse of the stored tree.
                    expected.typdefault.clone_from(&ty.typdefault);
                    expected.typdefaultbin.clone_from(&ty.typdefaultbin);
                }
                ensure(ty == expected)?;
                if base.oid >= first {
                    refs.row_types.insert(base.oid);
                }
                for dep in DependencyEdge::references(Address::row_type(ty.oid), &refs, None)? {
                    ensure(edges.remove(&dep))?;
                }
                ensure(edges.remove(&edge(
                    Address::row_type(ty.oid),
                    Address::namespace(ty.typnamespace),
                    Normal,
                )))?;
                continue;
            }
            ensure(
                classes
                    .get(&ty.typrelid)
                    .is_some_and(|c| c.reltype == ty.oid && ty.typtype == "c"),
            )?;
        }
        for d in self.all::<DefaultExpr>()? {
            let target = self.require::<Attribute>((i64::from(d.adrelid) << 16) | d.adnum)?;
            let kind = if !target.attgenerated.is_empty() {
                let (values, refs) = query::codec::decode_expressions(d.adrelid, d.adbin.as_bytes(), &self.resolver())
                    .map_err(|_| Error::InvalidCatalog)?;
                ensure(values.len() == 1)?;
                if target.attgenerated == "v" {
                    ensure(target.atttypid.is_builtin() && values[0].virtual_dependency().is_none())?;
                }
                let mut refs = refs;
                let local = refs.relations.remove(&d.adrelid).ok_or(Error::InvalidCatalog)?;
                for dependency in DependencyEdge::references(Address::default_expr(d.oid), &refs, None)? {
                    ensure(edges.remove(&dependency))?;
                }
                for num in local {
                    ensure(edges.remove(&edge(Address::default_expr(d.oid), Address::column(d.adrelid, num.into())?, Normal)))?;
                }
                Internal
            } else {
                let refs = d.dependencies(self.resolver())?;
                for dependency in DependencyEdge::references(Address::default_expr(d.oid), &refs, None)? {
                    ensure(edges.remove(&dependency))?;
                }
                Auto
            };
            ensure(
                defaults.remove(&(d.adrelid, d.adnum))
                    && edges.remove(&edge(
                        Address::default_expr(d.oid),
                        Address::column(d.adrelid, d.adnum)?,
                        kind,
                    )),
            )?;
        }
        let mut owned = BTreeMap::new();
        let mut check_counts = BTreeMap::<Oid, i64>::new();
        let mut primary_owners = BTreeSet::new();
        for c in self.all::<Constraint>()? {
            let address = Address::constraint(c.oid);
            if c.contypid != Oid::INVALID {
                let ty = self.require::<TypeDefinition>(c.contypid)?;
                ensure(c.conrelid == Oid::INVALID && matches!(c.contype.as_str(), "c" | "n") && ty.typtype == "d"
                    && c.connamespace == ty.typnamespace && matches!(c.convalidated, 0 | 1) && c.conenforced == 1
                    && edges.remove(&edge(address, Address::row_type(c.contypid), Auto)))?;
                if c.contype == "n" {
                    ensure(ty.typnotnull == 1 && c.conbin.is_none() && c.convalidated == 1)?;
                    continue;
                }
                let (_, refs) = self.domain_check_definition(&c)?;
                for dep in DependencyEdge::references(address, &refs, None)? {
                    ensure(edges.remove(&dep))?;
                }
                continue;
            }
            if c.contype == "c" {
                *check_counts.entry(c.conrelid).or_default() += 1;
                let inherited = inherited_checks.remove(&(c.conrelid,c.conname.clone())).unwrap_or_default();
                if ordinary.contains_key(&c.conrelid) {
                    ensure(c.coninhcount == inherited && (inherited > 0 || c.conislocal == 1))?;
                } else {
                    ensure(matches!((c.conislocal, c.coninhcount), (1, 0) | (0, 1)))?;
                }
                if c.connoinherit != 0 {
                    ensure(c.connoinherit == 1 && c.conislocal == 1
                        && classes.get(&c.conrelid).is_some_and(|t| t.relkind == "r"))?;
                }
                if c.coninhcount == 1 && !ordinary.contains_key(&c.conrelid) {
                    let parent = partition_parents.get(&c.conrelid).ok_or(Error::InvalidCatalog)?;
                    ensure(self.children::<Constraint>(Oid(2665), *parent)?.iter().any(|p| {
                        p.contype == "c" && p.conname == c.conname && p.convalidated <= c.convalidated
                    }))?;
                }
            } else if c.conparentid != Oid::INVALID {
                let p = self.require::<Constraint>(c.conparentid)?;
                let (leaf, parent) = if c.contype == "f" && c.conrelid == p.conrelid {
                    ensure(self.partition_link(c.conindid)?.inhparent == p.conindid)?;
                    (c.confrelid, p.confrelid)
                } else {
                    if c.contype == "f" {
                        ensure(c.conindid == p.conindid && c.confrelid == p.confrelid)?;
                    } else {
                        ensure(self.partition_link(c.conindid)?.inhparent == p.conindid)?;
                    }
                    (c.conrelid, p.conrelid)
                };
                ensure(c.conislocal == 0 && c.coninhcount == 1 && c.contype == p.contype
                    && partition_parents.get(&leaf) == Some(&parent)
                    && edges.remove(&edge(address, Address::constraint(p.oid), DependencyKind::PartitionPrimary))
                    && edges.remove(&edge(address, Address::relation(leaf), DependencyKind::PartitionSecondary)))?;
            } else if c.contype != "n" {
                ensure(c.conislocal == 1 && c.coninhcount == 0)?;
            }
            if c.contype == "c" {
                ensure(
                    c.conindid == Oid::INVALID
                        && matches!((c.conenforced, c.convalidated), (0, 0) | (1, 0 | 1))
                        && classes
                            .get(&c.conrelid)
                            .is_some_and(|t| matches!(t.relkind.as_str(), "r" | "p" | "f") && t.relnamespace == c.connamespace),
                )?;
                let (_, refs) = self.check_expression(&c)?;
                for dependency in DependencyEdge::references(address, &refs, Some(c.conrelid))? {
                    ensure(edges.remove(&dependency))?;
                }
                constraint_columns.remove(&address);
                continue;
            }
            ensure(c.conbin.is_none() && match (c.conenforced, c.convalidated) {
                (1, 1) => true,
                (1, 0) => matches!(c.contype.as_str(), "f" | "n"),
                (0, 0) => c.contype == "f",
                _ => false,
            })?;
            if c.contype == "t" {
                ensure(self.children::<Trigger>(Oid(2699), c.oid)?.len() == 1
                    && constraint_columns.remove(&address) == Some(Address::relation(c.conrelid))
                    && edges.remove(&edge(address, Address::relation(c.conrelid), Auto)))?;
                continue;
            }
            if c.contype == "f" {
                let fk = self.foreign_key(&c)?;
                let child = self.require::<Class>(fk.child)?;
                let parent = self.require::<Class>(fk.parent)?;
                ensure(crate::foreign_key::persistence_error(&child.relpersistence, &parent.relpersistence).is_none())?;
                let triggers = self.children::<Trigger>(Oid(2699), c.oid)?;
                let owner = (c.conparentid != Oid::INVALID).then(|| self.require::<Constraint>(c.conparentid)).transpose()?;
                let specs = c.foreign_triggers(owner.as_ref())?;
                ensure(triggers.len() == specs.len())?;
                for spec in specs {
                    // ALTER TRIGGER and ALTER TABLE may change the name and
                    // firing mode. All other RI fields derive from the key.
                    let parent = self.foreign_trigger_parent(c.conparentid, spec.function)?;
                    ensure(triggers.iter().any(|t| {
                        let mut expected = spec.row(&c, t.oid);
                        expected.tgparentid = parent;
                        expected.tgname.clone_from(&t.tgname);
                        expected.tgenabled.clone_from(&t.tgenabled);
                        *t == expected
                    }))?;
                }
                let index = self.require::<IndexEntry>(c.conindid)?;
                let keys = index.indkey.split_whitespace().take(usize::try_from(index.indnkeyatts)?).map(|v| v.parse::<i64>().map_err(|_| Error::InvalidCatalog))
                    .collect::<Result<BTreeSet<_>>>()?;
                let target = crate::foreign_key::numbers(c.confkey.as_deref().ok_or(Error::InvalidCatalog)?)?;
                ensure(index.indrelid == fk.parent && index.indisunique == 1 && index.indpred.is_none()
                    && index.indexprs.is_none() && keys.len() == target.len() && target.iter().all(|n| keys.contains(n)))?;
                for dependency in c.foreign_dependencies()? {
                    ensure(edges.remove(&dependency))?;
                }
                continue;
            }
            if c.condeferrable != 0 && matches!(c.contype.as_str(), "p" | "u" | "x") {
                let triggers = self.children::<Trigger>(Oid(2699), c.oid)?;
                let [trigger] = triggers.as_slice() else { return Err(Error::InvalidCatalog); };
                let mut expected = c.index_trigger(trigger.oid);
                expected.tgname.clone_from(&trigger.tgname);
                expected.tgenabled.clone_from(&trigger.tgenabled);
                ensure(*trigger == expected)?;
            }
            if c.contype == "x" {
                let index = self.require::<IndexEntry>(c.conindid)?;
                let count = usize::try_from(index.indnkeyatts)?;
                let attrs = self.attributes(c.conindid)?;
                let keys = attrs.get(..count).ok_or(Error::InvalidCatalog)?;
                ensure(index.indrelid == c.conrelid && index.indisexclusion == 1
                    && index.indisunique == 0 && index.indisprimary == 0 && index.is_tuple()
                    && c.conkey == format!("{{{}}}", index.indkey.split_whitespace().take(count).collect::<Vec<_>>().join(","))
                    && c.conexclop == Some(self.exclusion_operators(
                        self.index_access(self.require::<Class>(c.conindid)?.relam, &index)?, keys,
                    )?))?;
                ensure(owned.insert(c.conindid, (c, 0)).is_none())?;
                continue;
            }
            if matches!(c.contype.as_str(), "p" | "u") {
                let index = self.require::<IndexEntry>(c.conindid)?;
                let rel = c.conrelid;
                ensure(index.indrelid == rel && index.indisunique == 1
                    && index.indisprimary == i64::from(c.contype == "p")
                    && index.indpred.is_none() && index.indexprs.is_none()
                    && c.conkey == format!("{{{}}}", index.indkey.split_whitespace()
                        .take(usize::try_from(index.indnkeyatts)?).collect::<Vec<_>>().join(","))
                    && classes.get(&rel).is_some_and(|base| base.relnamespace == c.connamespace))?;
                if c.contype == "p" {
                    ensure(primary_owners.insert(rel))?;
                }
                let mut keys = Vec::new();
                for key in index.indkey.split(' ') {
                    let num = key.parse::<i64>().map_err(|_| Error::InvalidCatalog)?;
                    ensure(num > 0 && edges.remove(&edge(address, Address::column(rel, num)?, Auto)))?;
                    let attr = self.require::<Attribute>((i64::from(rel) << 16) | num)?;
                    ensure(attr.attisdropped == 0
                        && (c.contype != "p" || keys.len() >= usize::try_from(index.indnkeyatts)? || attr.attnotnull == 1))?;
                    keys.push(num);
                }
                ensure(index.indnatts == keys.len() as i64 && (1..=index.indnatts).contains(&index.indnkeyatts))?;
                let first = *keys.first().ok_or(Error::InvalidCatalog)?;
                ensure(owned.insert(c.conindid, (c, first)).is_none())?;
                continue;
            }
            let column = constraint_columns
                .remove(&address)
                .ok_or(Error::InvalidCatalog)?;
            let rel = c.conrelid;
            let num = i64::from(column.sub_id);
            ensure(
                column == Address::column(rel, num)?
                    && edges.remove(&edge(address, column, Auto))
                    && classes
                        .get(&rel)
                        .is_some_and(|base| base.relnamespace == c.connamespace),
            )?;
            match c.contype.as_str() {
                "n" => {
                    let name = required.remove(&(rel, num)).ok_or(Error::InvalidCatalog)?;
                    let inherited = partition_parents.get(&rel).and_then(|id| parent_required.get(id))
                        .is_some_and(|cols| cols.contains(&name));
                    let count = inherited_required.remove(&(rel,name)).unwrap_or_else(||i64::from(inherited));
                    ensure(c.connoinherit == 0 || (count == 0 && classes.get(&rel).is_some_and(|t| t.relkind == "r")))?;
                    ensure(c.conindid == Oid::INVALID
                        && c.coninhcount == count
                        && (c.conislocal == 1 || (count > 0 && c.conislocal == 0)))?;
                }
                _ => return Err(Error::InvalidCatalog),
            }
        }
        for entry in self.all::<IndexEntry>()? {
            let id = entry.indexrelid;
            if id < first {
                ensure(TABLES.iter().flat_map(|d| d.indexes).any(|i| i.oid == id)
                    || shared_toast.contains(&(entry.indrelid, id)))?;
                continue;
            }
            ensure(indexes.remove(&id))?;
            let idx = &classes[&id];
            let rel = entry.indrelid;
            let base = classes.get(&rel).ok_or(Error::InvalidCatalog)?;
            if base.relkind == "t" {
                // Checked as a pair against the owning relation above.
                continue;
            }
            let attributes = self.attributes(id)?;
            let keys = attributes.get(..usize::try_from(entry.indnkeyatts)?).ok_or(Error::InvalidCatalog)?;
            let access = self.index_access(idx.relam, &entry)?;
            let crate::index_keys::StoredKeys { parts, refs, .. } = self.index_parts(&entry)?;
            ensure(entry.indclass == access.class_vector(self, keys, &parts)?)?;
            ensure(entry.indcollation == IndexEntry::collations(keys))?;
            for opclass in access.referenced_classes(&parts) {
                ensure(edges.remove(&edge(Address::relation(id), Address::opclass(opclass), DependencyKind::Normal)))?;
            }
            ensure(idx.relpersistence == base.relpersistence && (idx.relkind == "I") == (base.relkind == "p"))?;
            if idx.relispartition != 0 {
                let link = self.partition_link(idx.oid)?;
                let parent = self.require::<IndexEntry>(link.inhparent)?;
                ensure(partition_parents.get(&rel) == Some(&parent.indrelid))?;
                ensure(edges.remove(&edge(Address::relation(idx.oid), Address::relation(link.inhparent), DependencyKind::PartitionPrimary)))?;
                ensure(edges.remove(&edge(Address::relation(idx.oid), Address::relation(rel), DependencyKind::PartitionSecondary)))?;
            }
            let clustered = entry.is_clustered_key(idx);
            if clustered {
                ensure(base.relkind == "r" && entry.indisunique == 1 && entry.indimmediate == 1
                    && entry.indnkeyatts > 0 && entry.indexprs.is_none() && entry.indpred.is_none())?;
                let mut numbers = entry.indkey.split_ascii_whitespace();
                for position in 1..=entry.indnkeyatts {
                    let number = numbers.next().and_then(|n| n.parse::<i64>().ok()).ok_or(Error::InvalidCatalog)?;
                    ensure(primary.remove(&(rel, position)) == Some(number))?;
                }
            }
            if entry.is_tuple() {
                ensure((idx.relkind == "I" || clustered) == (idx.relfilenode.0 == 0))?;
                ensure(
                    idx.relnatts == parts.len() as i64
                        && idx.relnamespace == base.relnamespace
                        && entry.indislive == 1
                        && match (entry.indisvalid, entry.indisready, idx.relkind.as_str()) {
                            (1, 1, _) | (0, 1, "I") => true,
                            (0, 0, "i") => access == crate::IndexAccess::Btree && entry.indisunique == 0
                                && entry.indexprs.is_some(),
                            _ => false,
                        }
                        && matches!(entry.indisunique, 0 | 1),
                )?;
                let attrs = attributes;
                let mut expected = self.index_attributes(id, rel, &parts)?;
                for ((attr, key), part) in attrs.iter().zip(&mut expected).zip(&parts) {
                    if matches!(part, crate::IndexPart::Expression(_, _)) {
                        key.attstattarget = attr.attstattarget;
                    }
                }
                ensure(attrs == expected)?;
                if let Some((c, _)) = owned.remove(&id) {
                    ensure((entry.indisexclusion != 0) == (c.contype == "x"))?;
                    if c.contype == "x" {
                        for dep in DependencyEdge::references(Address::constraint(c.oid), &refs, Some(rel))? {
                            ensure(edges.remove(&dep))?;
                        }
                    }
                    ensure(c.conname == idx.relname
                        && edges.remove(&edge(Address::relation(id), Address::constraint(c.oid), Internal)))?;
                } else {
                    ensure(entry.indisprimary == 0 && entry.indisexclusion == 0)?;
                    for dependency in DependencyEdge::references(Address::relation(id), &refs, Some(rel))? {
                        ensure(edges.remove(&dependency))?;
                    }
                }
                continue;
            }
            let num = entry
                .indkey
                .parse::<i64>()
                .map_err(|_| Error::InvalidCatalog)?;
            ensure(
                matches!(base.relkind.as_str(), "r" | "m")
                    && base.oid >= first
                    && num > 0
                    && num <= base.relnatts
                    && idx.relnamespace == base.relnamespace
                    && entry.indisvalid == 1
                    && matches!(entry.indisunique, 0 | 1)
                    && matches!(entry.indisprimary, 0 | 1),
            )?;
            let attr = self.require::<Attribute>((i64::from(rel) << 16) | num)?;
            ensure(attr.attisdropped == 0 && attr._id == entry._column)?;
            ensure(attributes == [attr.into_index(id, 1)?])?;
            if !clustered {
                ensure(idx.relfilenode.0 != 0)?;
            }
            let owner = if let Some((c, slot)) = owned.remove(&id) {
                ensure(
                    c.conrelid == rel
                        && slot == num
                        && c.conname == idx.relname
                        && (c.contype == "p") == (entry.indisprimary != 0)
                        && entry.indisunique == 1,
                )?;
                edge(Address::relation(id), Address::constraint(c.oid), Internal)
            } else {
                ensure(entry.indisprimary == 0)?;
                edge(Address::relation(id), Address::column(rel, num)?, Auto)
            };
            ensure(edges.remove(&owner))?;
        }
        ensure(
            classes.values().all(|c| c.relchecks == check_counts.get(&c.oid).copied().unwrap_or_default())
                && inherited_required.is_empty() && inherited_checks.is_empty() && key_columns.is_empty()
                && edges.is_empty()
                && sequences.is_empty()
                && owned.is_empty()
                && indexes.is_empty()
                && required.is_empty()
                && defaults.is_empty()
                && primary.is_empty(),
        )
    }
}

// Fault-injection builds check both directions of every user index after
// recovery. A production restart must not materialize all user keys.
#[cfg(any(test, feature = "catalog-test"))]
impl Reader<'_> {
    pub(super) fn verify_user_indexes(self, table: &Table) -> Result<()> {
        use crate::storage::Records;
        let records = |tablet| Records {
            snapshot: self.snapshot,
            tablet,
        };
        if table.indexes.is_empty() {
            return Ok(());
        }
        let descriptor = table.clone().into_descriptor()?;
        for index in &table.indexes {
            let mut keys = BTreeMap::new();
            let mut ranges = row_store::brin::Summaries::default();
            let brin = index.access == crate::IndexAccess::Brin;
            records(table.tablet).range(&[], None, |key, row| -> Result<()> {
                for encoded in descriptor
                    .index_target(index.oid)?
                    .backfill(descriptor.codec(), key, row)
                    .map_err(|_| Error::InvalidCatalog)?
                {
                    if brin {
                        ranges.add(key, &encoded.key).map_err(|_| Error::InvalidCatalog)?;
                    } else {
                        ensure(keys.insert(encoded.key, encoded.value.unwrap_or_else(|| key.to_vec())).is_none())?;
                    }
                }
                Ok(())
            })?;
            if brin {
                keys.extend(ranges.entries().map(|(key, value)| (key.to_vec(), value.to_vec())));
            }
            records(index.tablet).range(&[], None, |key, locator| {
                ensure(keys.remove(key).as_deref() == Some(locator))
            })?;
            // Missing ranges are legal after invalidation or desummarization.
            ensure(brin || keys.is_empty())?;
        }
        Ok(())
    }
}
