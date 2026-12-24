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

//! Snapshot-local dependency traversal. Collect the entire union before
//! rejecting normal dependencies or deleting any rows.
use super::*;
use crate::DependencyEdge;
use sql_types::postgres::identifier::quote;
use std::collections::{BTreeMap, BTreeSet};

pub use catalog_types::change::DropBehavior;

/// Normal edges to a whole relation include regclass constants in stored
/// expressions. Describe the user-visible owner of each expression, omitting
/// objects that disappear automatically with their owning relation.
fn drop_dependents(
    read: Reader<'_>, root: ObjectAddress, path: crate::SearchPath<'_>,
    dropping: &dyn Fn(ObjectAddress) -> bool,
) -> Result<Vec<crate::Dependent>, Error> {
    if root.class_id == TypeDefinition::DEF.oid {
        return read.resolver().with_search_path(path).type_dependents_except(root.object_id, dropping);
    }
    if (root.class_id != Class::DEF.oid && root.class_id != Constraint::DEF.oid) || root.sub_id != 0 {
        return Ok(Vec::new());
    }
    let resolver = read.resolver().with_search_path(path);
    let name = |oid| resolver.relation_label(oid)?.ok_or(Error::InvalidCatalog);
    let mut objects = Vec::new();
    let ty = if root.class_id == Class::DEF.oid {
        read.require::<Class>(root.object_id)?.reltype
    } else {
        Oid::INVALID
    };
    if ty != Oid::INVALID {
        for dep in read.incoming(ObjectAddress::row_type(ty))? {
            if dep.classid == Constraint::DEF.oid && dep.deptype == "n" {
                let check = read.require::<Constraint>(dep.objid)?;
                if check.contypid != Oid::INVALID && !dropping(ObjectAddress::row_type(check.contypid)) {
                    objects.push((dep.objid, format!("constraint {}", quote(check.conname))));
                }
            }
            if dep.classid == Cast::DEF.oid {
                objects.push((dep.objid, resolver.cast_label(dep.objid)?));
            }
            if dep.classid == Proc::DEF.oid {
                let function = resolver.object_name(Oid::REGPROCEDURE, dep.objid)?;
                objects.push((dep.objid, format!("function {function}")));
            }
        }
    }
    for dep in read.incoming(root)? {
        let edge = dep.edge()?;
        if edge.kind != DependencyKind::Normal {
            continue;
        }
        let object = edge.dependent;
        // A whole-table DROP covers dependencies on individual attributes
        // even when no redundant edge to the relation was recorded.
        if edge.referenced != root && object.class_id != Rewrite::DEF.oid
            && object.class_id != Constraint::DEF.oid && object.class_id != Policy::DEF.oid {
            continue;
        }
        let id = object.object_id;
        let label = match object.class_id {
            oid if oid == DefaultExpr::DEF.oid => {
                let value = read.require::<DefaultExpr>(id)?;
                if dropping(ObjectAddress::relation(value.adrelid))
                    || dropping(ObjectAddress::column(value.adrelid, value.adnum)?)
                { continue; }
                resolver.default_label(&value)?
            }
            oid if oid == Constraint::DEF.oid => {
                let constraint = read.require::<Constraint>(id)?;
                if dropping(ObjectAddress::relation(constraint.conrelid)) || constraint.conrelid == root.object_id {
                    continue;
                }
                match constraint.contype.as_str() {
                    "c" if edge.referenced == root => {}
                    "f" if constraint.confrelid == root.object_id => {
                        let mut owner = constraint;
                        while owner.conparentid != Oid::INVALID {
                            owner = read.require::<Constraint>(owner.conparentid)?;
                        }
                        if !dropping(ObjectAddress::relation(owner.conrelid)) {
                            objects.push((owner.oid, format!("constraint {} on table {}", quote(owner.conname), name(owner.conrelid)?)));
                        }
                        continue;
                    }
                    _ => continue,
                }
                if constraint.contypid != Oid::INVALID {
                    format!("constraint {}", quote(constraint.conname))
                } else {
                    format!("constraint {} on table {}", quote(constraint.conname), name(constraint.conrelid)?)
                }
            }
            oid if oid == Policy::DEF.oid => {
                let policy = read.require::<Policy>(id)?;
                if dropping(ObjectAddress::relation(policy.polrelid)) || policy.polrelid == root.object_id {
                    continue;
                }
                format!("policy {} on table {}", quote(policy.polname), name(policy.polrelid)?)
            }
            oid if oid == Statistics::DEF.oid => {
                let stats = read.require::<Statistics>(id)?;
                if dropping(ObjectAddress::relation(stats.stxrelid)) { continue; }
                format!("statistics object {}", quote(stats.stxname))
            }
            oid if oid == Rewrite::DEF.oid => {
                let rule = read.require::<Rewrite>(id)?;
                if dropping(ObjectAddress::relation(rule.ev_class)) { continue; }
                if rule.is_write_rule() { rule.description(read)? }
                else { format!("{} {}", rule.view_kind(read)?, name(rule.ev_class)?) }
            }
            oid if oid == Class::DEF.oid && object.sub_id == 0 => {
                let Some(index) = read.get::<IndexEntry>(id)? else { continue };
                if dropping(ObjectAddress::relation(index.indrelid)) { continue; }
                format!("index {}", name(id)?)
            }
            _ => continue,
        };
        objects.push((id, label));
    }
    objects.sort_by_key(|(id, _)| *id);
    objects.dedup();
    Ok(objects.into_iter().map(|(_, name)| name.into()).collect())
}

// Dropping a table or attribute also removes its owned sequences. Other
// tables can depend on those sequences through defaults or stored expressions.
fn sequence_blockers(
    read: Reader<'_>, root: ObjectAddress, path: crate::SearchPath<'_>,
    dropping: impl Fn(ObjectAddress) -> bool,
) -> Result<Vec<crate::Dependent>, Error> {
    let mut blockers = Vec::new();
    if root.class_id != Class::DEF.oid { return Ok(blockers); }
    let resolver = read.resolver().with_search_path(path);
    for sequence in read.owned_sequences(root)? {
        let address = ObjectAddress::relation(sequence.oid);
        if dropping(address) { continue; }
        for mut user in drop_dependents(read, address, path, &dropping)? {
            let name = resolver.relation_label(sequence.oid)?.ok_or(Error::InvalidCatalog)?;
            user.via = Some(format!("sequence {name}"));
            blockers.push(user);
        }
    }
    Ok(blockers)
}

/// A deletion closure is tied to the writer that read the graph. A lock
/// conflict or a stale descriptor discards the entire statement attempt.
pub struct DependencyClosure<'a> {
    writer: Writer<'a>,
    order: Vec<ObjectAddress>,
    selected: BTreeSet<ObjectAddress>,
    explicit_owners: BTreeSet<Oid>,
    cleared_defaults: BTreeSet<ObjectAddress>,
    revised_owners: BTreeSet<Oid>,
    constraint_owners: BTreeSet<Oid>,
}

impl Rewrite {
    fn is_write_rule(&self) -> bool {
        matches!(self.ev_type.as_str(), "2" | "3" | "4")
    }

    pub(super) fn description(&self, read: Reader<'_>) -> Result<String, Error> {
        let owner = read.require::<Class>(self.ev_class)?;
        let kind = if owner.relkind == "v" { "view" } else { "table" };
        if !self.is_write_rule() {
            // The view's SELECT rule is named as a row-type user, without
            // quoting it as an identifier in an executable SQL command.
            return Ok(format!("rule {} on {kind} {}", self.rulename, owner.relname));
        }
        Ok(format!("rule {} on {kind} {}", quote(self.rulename.clone()), quote(owner.relname)))
    }
}

impl CatalogEdit<'_> {
    pub fn dependency_closure(
        &self,
        roots: &[ObjectAddress],
        behavior: DropBehavior,
    ) -> Result<DependencyClosure<'_>, Error> {
        self.plan_deletions(roots.iter().map(|&root| (root, behavior)))
    }

    pub fn describe_blockers(
        &self, roots: &[ObjectAddress], path: crate::SearchPath<'_>,
    ) -> Result<Option<Error>, Error> {
        let read = self.writer().read;
        let resolver = read.resolver().with_search_path(path);
        let mut blockers = Vec::new();
        for &root in roots {
            if root.class_id == ForeignDataWrapper::DEF.oid || root.class_id == ForeignServer::DEF.oid {
                let source = if root.class_id == ForeignDataWrapper::DEF.oid {
                    format!("foreign-data wrapper {}", quote(read.require::<ForeignDataWrapper>(root.object_id)?.fdwname))
                } else {
                    format!("server {}", quote(read.require::<ForeignServer>(root.object_id)?.srvname))
                };
                let mut dependents = Vec::new();
                let mut pending = vec![(root, None)];
                while let Some((parent, via)) = pending.pop() {
                    for dep in read.incoming(parent)? {
                        let target = dep.edge()?.dependent;
                        let object = if target.class_id == ForeignServer::DEF.oid {
                            let label = format!("server {}", quote(read.require::<ForeignServer>(target.object_id)?.srvname));
                            pending.push((target, Some(label.clone())));
                            label
                        } else if target.class_id == Class::DEF.oid {
                            format!("foreign table {}", resolver.relation_label(target.object_id)?.ok_or(Error::InvalidCatalog)?)
                        } else { continue };
                        dependents.push(crate::Dependent { object, via: via.clone() });
                    }
                }
                if !dependents.is_empty() {
                    return Ok(Some(Error::ObjectInUse(source, dependents)));
                }
            }
            if root.class_id == Extension::DEF.oid {
                let extension = read.require::<Extension>(root.object_id)?;
                let mut blockers = BTreeMap::new();
                for member in read.incoming(root)? {
                    if member.classid != OperatorClass::DEF.oid || member.deptype != "e" {
                        continue;
                    }
                    let class = read.require::<OperatorClass>(member.objid)?;
                    let method = read.require::<AccessMethod>(class.opcmethod)?;
                    let via = format!("operator class {} for access method {}", resolver.opclass_label(&class)?, method.amname);
                    for dep in read.incoming(ObjectAddress::opclass(class.oid))? {
                        if dep.classid == Class::DEF.oid && dep.deptype == "n" {
                            let label = resolver.relation_label(dep.objid)?.ok_or(Error::InvalidCatalog)?;
                            blockers.insert(dep.objid, crate::Dependent {
                                object: format!("index {label}"), via: Some(via.clone()),
                            });
                        }
                    }
                }
                if !blockers.is_empty() {
                    let name = format!("extension {}", quote(extension.extname));
                    return Ok(Some(Error::ObjectInUse(name, blockers.into_values().collect())));
                }
            }
            let mut dependents = drop_dependents(read, root, path, &|id| roots.contains(&id))?;
            dependents.extend(sequence_blockers(read, root, path, |id| roots.contains(&id))?);
            if !dependents.is_empty() {
                let source = if root.class_id == TypeDefinition::DEF.oid {
                    format!("type {}", resolver.format_type(root.object_id, None)?)
                } else {
                    let class = read.require::<Class>(root.object_id)?;
                    let kind = match class.relkind.as_str() {
                        "S" => "sequence",
                        "v" => "view",
                "m" => "materialized view",
                        _ => "table",
                    };
                    let name = resolver.relation_label(class.oid)?.ok_or(Error::InvalidCatalog)?;
                    format!("{kind} {name}")
                };
                if roots.len() == 1 {
                    return Ok(Some(Error::ObjectInUse(source, dependents)));
                }
                for mut dependent in dependents {
                    if !blockers.iter().any(|d: &crate::Dependent| d.object == dependent.object) {
                        dependent.via.get_or_insert_with(|| source.clone());
                        blockers.push(dependent);
                    }
                }
            }
        }
        Ok((!blockers.is_empty()).then_some(Error::ObjectsInUse(blockers)))
    }

    /// Describe a rejected deletion without changing the selected objects.
    /// A view's SELECT rule is internal, so show its owner and use that view
    /// as the parent when reporting the next layer of dependents.
    fn column_blockers(
        &self, root: ObjectAddress, roots: &BTreeMap<ObjectAddress, DropBehavior>,
    ) -> Result<Option<Error>, Error> {
        let read = self.writer().read;
        let resolver = read.resolver().with_search_path(self.path);
        let name = |oid| resolver.relation_label(oid)?.ok_or(Error::InvalidCatalog);
        let mut pending = std::collections::VecDeque::from([(root, None)]);
        let mut seen = BTreeSet::new();
        let mut blockers = Vec::new();
        while let Some((object, via)) = pending.pop_front() {
            for row in read.incoming(object)? {
                let edge = row.edge()?;
                if edge.kind != DependencyKind::Normal || roots.contains_key(&edge.dependent) {
                    continue;
                }
                let label = if row.classid == Rewrite::DEF.oid {
                    let rule = read.require::<Rewrite>(row.objid)?;
                    let owner = ObjectAddress::relation(rule.ev_class);
                    if roots.contains_key(&owner) { continue; }
                    if rule.is_write_rule() {
                        if !seen.insert(edge.dependent) { continue; }
                        rule.description(read)?
                    } else {
                        if !seen.insert(owner) { continue; }
                        let label = format!("{} {}", rule.view_kind(read)?, name(rule.ev_class)?);
                        pending.push_back((owner, Some(label.clone())));
                        label
                    }
                } else if row.classid == Proc::DEF.oid {
                    if !seen.insert(edge.dependent) { continue; }
                    format!("function {}", resolver.object_name(Oid::REGPROCEDURE, row.objid)?)
                } else if row.classid == DefaultExpr::DEF.oid {
                    let expr = read.require::<DefaultExpr>(row.objid)?;
                    let column = ObjectAddress::column(expr.adrelid, expr.adnum)?;
                    if roots.contains_key(&column) || !seen.insert(column) { continue; }
                    let label = resolver.default_label(&expr)?;
                    pending.push_back((column, Some(label.clone())));
                    label
                } else if row.classid == Trigger::DEF.oid {
                    let trigger = read.require::<Trigger>(row.objid)?;
                    if roots.contains_key(&ObjectAddress::relation(trigger.tgrelid)) || !seen.insert(edge.dependent) {
                        continue;
                    }
                    format!("trigger {} on table {}", quote(trigger.tgname), name(trigger.tgrelid)?)
                } else if row.classid == Constraint::DEF.oid {
                    let key = read.require::<Constraint>(row.objid)?;
                    if roots.contains_key(&ObjectAddress::relation(key.conrelid)) { continue; }
                    if !seen.insert(edge.dependent) { continue; }
                    if key.contypid != Oid::INVALID {
                        format!("constraint {}", quote(key.conname))
                    } else {
                        format!("constraint {} on table {}", quote(key.conname), name(key.conrelid)?)
                    }
                } else {
                    continue;
                };
                blockers.push(crate::Dependent { object: label, via: via.clone() });
            }
        }
        blockers.extend(sequence_blockers(read, root, self.path, |id| roots.contains_key(&id))?);
        if blockers.is_empty() { return Ok(None); }
        let table = read.require::<Class>(root.object_id)?;
        let key = (i64::from(table.oid) << 16) | i64::from(root.sub_id);
        let column = read.require::<Attribute>(key)?;
        let kind = if table.relkind == "c" { "composite type" } else { "table" };
        let label = format!("column {} of {kind} {}", quote(column.attname), name(table.oid)?);
        Ok(Some(Error::ObjectInUse(label, blockers)))
    }

    /// Each ALTER subcommand owns its drop policy. Build one closure so
    /// shared dependents are locked and removed only once.
    pub fn plan_deletions(
        &self,
        targets: impl Iterator<Item = (ObjectAddress, DropBehavior)>,
    ) -> Result<DependencyClosure<'_>, Error> {
        self.plan_deletion_roots(targets.collect())
    }

    fn plan_deletion_roots(
        &self,
        roots: BTreeMap<ObjectAddress, DropBehavior>,
    ) -> Result<DependencyClosure<'_>, Error> {
        let writer = self.writer();
        let order = deletion_order(&roots, |object, direction| {
            let rows = match direction {
                Direction::Incoming => writer.read.incoming(object)?,
                Direction::Outgoing => writer.read.outgoing(object)?,
            };
            rows.iter().map(Dependency::edge).collect()
        }).or_else(|error| {
            if matches!(error, Error::DependentObjects) {
                for (&root, &mode) in &roots {
                    if root.class_id != Constraint::DEF.oid || mode != DropBehavior::Restrict {
                        continue;
                    }
                    let blockers = drop_dependents(writer.read, root, self.path, &|id| roots.contains_key(&id))?;
                    if !blockers.is_empty() {
                        let key = writer.read.require::<Constraint>(root.object_id)?;
                        let table = writer.read.resolver().with_search_path(self.path)
                            .relation_label(key.conrelid)?.ok_or(Error::InvalidCatalog)?;
                        let label = format!("constraint {} on table {table}", quote(key.conname));
                        return Err(Error::ObjectInUse(label, blockers));
                    }
                }
                for root in roots.keys().filter(|r| r.class_id == Class::DEF.oid && r.sub_id > 0) {
                    if roots[root] != DropBehavior::Restrict { continue; }
                    if let Some(blocked) = self.column_blockers(*root, &roots)? {
                        return Err(blocked);
                    }
                }
                for root in roots.keys().filter(|r| r.class_id == Class::DEF.oid && r.sub_id == 0) {
                    let mut constraint_index = None;
                    for dependency in writer.read.outgoing(*root)? {
                        let edge = dependency.edge()?;
                        if edge.kind == DependencyKind::PartitionPrimary
                            && edge.dependent == *root && edge.referenced.class_id == Class::DEF.oid
                            && !roots.contains_key(&edge.referenced)
                        {
                            let child = writer.read.require::<Class>(root.object_id)?;
                            let parent = writer.read.require::<Class>(edge.referenced.object_id)?;
                            if parent.relkind == "I" {
                                return Err(Error::DependentIndex(child.relname, parent.relname));
                            }
                        }
                        if edge.kind == DependencyKind::Internal
                            && edge.dependent == *root && edge.referenced.class_id == Constraint::DEF.oid
                            && !roots.contains_key(&edge.referenced)
                        {
                            let owner = writer.read.require::<Constraint>(edge.referenced.object_id)?;
                            if owner.conindid == root.object_id {
                                constraint_index = Some(Error::ConstraintIndex {
                                    index: writer.read.require::<Class>(root.object_id)?.relname,
                                    constraint: owner.conname,
                                    table: writer.read.require::<Class>(owner.conrelid)?.relname,
                                });
                            }
                        }
                    }
                    // A pre-existing constraint may have been attached to
                    // an index partition after acquiring its internal edge.
                    if let Some(error) = constraint_index {
                        return Err(error);
                    }
                    let mut rules = BTreeSet::new();
                    for dependency in writer.read.incoming(*root)? {
                        let edge = dependency.edge()?;
                        if edge.kind == DependencyKind::Normal && edge.dependent.class_id == Rewrite::DEF.oid {
                            rules.insert(edge.dependent.object_id);
                        }
                    }
                    let mut blockers = Vec::new();
                    for oid in rules {
                        let rule = writer.read.require::<Rewrite>(oid)?;
                        if rule.is_write_rule() && !roots.contains_key(&ObjectAddress::relation(rule.ev_class)) {
                            blockers.push(crate::Dependent::from(rule.description(writer.read)?));
                        }
                    }
                    if !blockers.is_empty() {
                        let table = writer.read.require::<Class>(root.object_id)?;
                        return Err(Error::ObjectInUse(format!("table {}", quote(table.relname)), blockers));
                    }
                }
            }
            Err(error)
        })?;
        // Explicit targets have already been locked. Cascade can also
        // discover views through a source column or a namespace.
        for address in &order {
            if address.class_id == Rewrite::DEF.oid && !roots.contains_key(address) {
                let rule = writer.read.require::<Rewrite>(address.object_id)?;
                if rule.is_write_rule() && !order.contains(&ObjectAddress::relation(rule.ev_class)) {
                    let view = writer.read.require::<Class>(rule.ev_class)?;
                    self.lock_relation_path(view, catalog_storage::ObjectLockMode::AccessExclusive)?;
                }
            }
            if let Some(kind) = SupportKind::from_class(address.class_id) {
                if !roots.contains_key(address) { kind.lock(self, address.object_id)?; }
            }
            if address.class_id == Statistics::DEF.oid && !roots.contains_key(address) {
                self.lock_statistics(address.object_id)?;
            }
            if address.class_id == Cast::DEF.oid && !roots.contains_key(address) {
                self.lock_cast(address.object_id)?;
            }
            if address.class_id == Operator::DEF.oid && !roots.contains_key(address) {
                self.lock_operator(address.object_id, catalog_storage::ObjectLockMode::AccessExclusive)?;
            }
            if address.class_id == OperatorClass::DEF.oid && !roots.contains_key(address) {
                self.lock_operator_class(address.object_id, catalog_storage::ObjectLockMode::AccessExclusive)?;
            }
            if address.class_id == OperatorFamily::DEF.oid && !roots.contains_key(address) {
                self.lock_operator_family(address.object_id, catalog_storage::ObjectLockMode::AccessExclusive)?;
            }
            if (address.class_id == Trigger::DEF.oid || address.class_id == Policy::DEF.oid)
                && !roots.contains_key(address)
            {
                let table = if address.class_id == Trigger::DEF.oid {
                    writer.read.require::<Trigger>(address.object_id)?.tgrelid
                } else {
                    writer.read.require::<Policy>(address.object_id)?.polrelid
                };
                let owner = writer.read.require::<Class>(table)?;
                self.lock_relation_path(owner, catalog_storage::ObjectLockMode::AccessExclusive)?;
            }
            if address.class_id == ForeignServer::DEF.oid && !roots.contains_key(address) {
                self.lock_record(&writer.read.require::<ForeignServer>(address.object_id)?,
                    catalog_storage::ObjectLockKind::SchemaMember, catalog_storage::ObjectLockMode::AccessExclusive)?;
            }
            if address.class_id == Language::DEF.oid {
                self.lock_record(&writer.read.require::<Language>(address.object_id)?,
                    catalog_storage::ObjectLockKind::SchemaMember, catalog_storage::ObjectLockMode::AccessExclusive)?;
            }
            if address.class_id == Extension::DEF.oid && !roots.contains_key(address) {
                self.lock_extension(&writer.read.require::<Extension>(address.object_id)?)?;
            }
            if address.class_id == Proc::DEF.oid && !roots.contains_key(address) {
                self.lock_procedure(address.object_id, catalog_storage::ObjectLockMode::AccessExclusive)?;
            }
            if address.class_id == TypeDefinition::DEF.oid && !roots.contains_key(address) {
                let row = writer.read.require::<TypeDefinition>(address.object_id)?;
                if row.is_declared_scalar() || row.typtype == "m" {
                    self.lock_scalar_type(&row, catalog_storage::ObjectLockMode::AccessExclusive)?;
                }
            }
            if address.class_id != Class::DEF.oid
                || address.sub_id != 0
                || roots.contains_key(address)
            {
                continue;
            }
            let class = writer.read.require::<Class>(address.object_id)?;
            // Authorization belongs to explicit roots. A dependent view can
            // belong to another role even when the source is ours to drop.
            if matches!(class.relkind.as_str(), "p" | "c" | "S" | "v" | "f") {
                self.lock_relation_path(class, catalog_storage::ObjectLockMode::AccessExclusive)?;
            }
        }
        let selected: BTreeSet<_> = order.iter().copied().collect();
        // A referenced partition owns only the action branch. RESTRICT
        // must report the surviving logical constraint, even on empty heaps.
        for (&root, mode) in &roots {
            if root.class_id != Class::DEF.oid || root.sub_id != 0 || *mode != DropBehavior::Restrict { continue; }
            let read = writer.read;
            let mut blockers = Vec::new();
            let resolver = read.resolver().with_search_path(self.path);
            let label = |id| resolver.relation_label(id)?.ok_or(Error::InvalidCatalog);
            for mut key in read.children::<Constraint>(Oid(5003), root.object_id)? {
                if key.conparentid == Oid::INVALID { continue; }
                while key.conparentid != Oid::INVALID {
                    key = read.require::<Constraint>(key.conparentid)?;
                }
                if !selected.contains(&ObjectAddress::constraint(key.oid)) {
                    blockers.push(crate::Dependent::from(format!("constraint {} on table {}", quote(key.conname), label(key.conrelid)?)));
                }
            }
            if !blockers.is_empty() {
                return Err(Error::ObjectInUse(format!("table {}", label(root.object_id)?), blockers));
            }
        }
        // A normal dependency may remove a default while leaving both
        // its column and its table in place. Publish that schema change
        // together with any other column effects on the same owner.
        let mut cleared_defaults = BTreeSet::new();
        let mut revised_owners = BTreeSet::new();
        let mut constraint_owners = BTreeSet::new();
        let mut changed_domains = BTreeSet::new();
        for object in &order {
            if roots.contains_key(object) {
                continue;
            }
            let owner = if object.class_id == Constraint::DEF.oid {
                let c = writer.read.require::<Constraint>(object.object_id)?;
                if c.contypid != Oid::INVALID && !selected.contains(&ObjectAddress::row_type(c.contypid)) {
                    changed_domains.insert(c.contypid);
                }
                Some(c.conrelid)
            } else if object.class_id == Class::DEF.oid && object.sub_id == 0 {
                writer
                    .read
                    .get::<IndexEntry>(object.object_id)?
                    .map(|index| index.indrelid)
            } else {
                None
            };
            if let Some(oid) = owner.filter(|id| *id != Oid::INVALID) {
                if !selected.contains(&ObjectAddress::relation(oid)) {
                    revised_owners.insert(oid);
                    if object.class_id == Constraint::DEF.oid {
                        constraint_owners.insert(oid);
                    }
                }
            }
            if object.class_id != DefaultExpr::DEF.oid {
                continue;
            }
            let row = writer.read.require::<DefaultExpr>(object.object_id)?;
            let owner = ObjectAddress::column(row.adrelid, row.adnum)?;
            if !selected.contains(&owner) && !selected.contains(&owner.parent()) {
                cleared_defaults.insert(owner);
            }
        }
        for oid in changed_domains {
            let domain = writer.read.require::<TypeDefinition>(oid)?;
            self.lock_scalar_type(&domain, catalog_storage::ObjectLockMode::AccessExclusive)?;
            writer.invalidate_domain_users(oid)?;
        }
        Ok(DependencyClosure {
            writer,
            selected,
            cleared_defaults,
            revised_owners,
            constraint_owners,
            explicit_owners: roots
                .into_keys()
                .filter(|a| a.class_id == Class::DEF.oid && a.sub_id != 0)
                .map(|a| a.object_id)
                .collect(),
            order,
        })
    }

    /// A table lock protects its row type, attributes, defaults, constraints
    /// and indexes. A namespace lock protects membership while we lock tables.
    pub fn lock_schema_for_drop(&self, name: &str) -> Result<ObjectAddress, Error> {
        if temporary_schema(name) {
            return Err(Error::ProtectedSchema);
        }
        self.lock_namespace_root(name)
    }

    /// DISCARD removes the contents of this session's namespace, retaining
    /// its identity and dependencies for subsequent temporary objects.
    pub fn temporary_contents(
        &self, namespace: &TemporaryNamespace,
    ) -> Result<Option<DependencyClosure<'_>>, Error> {
        let root = match self.lock_temporary_root(namespace) {
            Ok(root) => root,
            Err(Error::SchemaNotFound) => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut plan = self.dependency_closure(&[root], DropBehavior::Cascade)?;
        plan.order.retain(|object| *object != root);
        plan.selected.remove(&root);
        Ok(Some(plan))
    }

    pub fn lock_temporary_root(&self, namespace: &TemporaryNamespace) -> Result<ObjectAddress, Error> {
        self.lock_namespace_root(namespace.name())
    }

    fn lock_namespace_root(&self, name: &str) -> Result<ObjectAddress, Error> {
        let namespace = self.lock_namespace(self.writer().read, name, true)?;
        Ok(ObjectAddress::namespace(namespace.oid))
    }
}

enum Direction {
    Incoming,
    Outgoing,
}

fn deletion_order(
    roots: &BTreeMap<ObjectAddress, DropBehavior>,
    mut edges: impl FnMut(ObjectAddress, Direction) -> Result<Vec<DependencyEdge>, Error>,
) -> Result<Vec<ObjectAddress>, Error> {
    // Finish all CASCADE paths first. If both policies reach a node,
    // its descendants have already been selected by the stronger policy.
    let mut pending: Vec<_> = roots.iter().map(|(&root, &mode)| (root, mode)).collect();
    pending.sort_unstable_by_key(|(_, mode)| *mode == DropBehavior::Cascade);
    let mut children = BTreeMap::new();
    let mut required = BTreeSet::new();
    let mut owners = BTreeMap::new();
    while let Some((object, behavior)) = pending.pop() {
        if children.contains_key(&object) || children.contains_key(&object.parent()) {
            continue;
        }
        // An internal component cannot be dropped on its own, even with
        // CASCADE. Reaching it indirectly redirects deletion to its owner.
        for edge in edges(object, Direction::Outgoing)? {
            if edge.kind == DependencyKind::PartitionPrimary && roots.contains_key(&object)
                && !roots.contains_key(&edge.referenced) {
                return Err(Error::DependentObjects);
            }
            if !matches!(edge.kind, DependencyKind::Internal | DependencyKind::Extension)
                || edge.dependent != object
            {
                continue;
            }
            if roots.contains_key(&object) {
                required.insert(edge.referenced);
            } else {
                owners.insert(object, edge.referenced);
                pending.push((edge.referenced, behavior));
            }
        }
        let mut next = Vec::new();
        for edge in edges(object, Direction::Incoming)? {
            next.push(edge.dependent);
            if edge.kind == DependencyKind::Normal && behavior == DropBehavior::Restrict {
                // It may also be an explicit root or reachable by an auto edge.
                required.insert(edge.dependent);
            } else {
                pending.push((edge.dependent, behavior));
            }
        }
        children.insert(object, next);
    }
    let covering = |object: ObjectAddress| {
        if children.contains_key(&object.parent()) {
            object.parent()
        } else {
            object
        }
    };
    if required
        .iter()
        .any(|&object| !children.contains_key(&covering(object)))
    {
        return Err(Error::DependentObjects);
    }

    // A later root can cover an earlier column. Normalize after collecting
    // all roots, then emit each object once, dependents before references.
    let mut order = Vec::with_capacity(children.len());
    let mut visited = BTreeSet::new();
    let mut stack = Vec::new();
    // Start at the requested objects. An earlier attnum may itself depend
    // on a later column and must not jump ahead of its siblings.
    for &start in roots.keys().chain(children.keys()) {
        stack.push((covering(start), false));
        while let Some((object, expanded)) = stack.pop() {
            if expanded {
                order.push(object);
            } else if visited.insert(object) {
                stack.push((object, true));
                for &child in children.get(&object).ok_or(Error::InvalidCatalog)? {
                    stack.push((covering(child), false));
                    // A view depends on the source through its SELECT rule.
                    // Visit the owner here so the rule precedes the view and
                    // the view precedes the source, regardless of OID order.
                    if let Some(&owner) = owners.get(&child) {
                        stack.push((covering(owner), false));
                    }
                }
            }
        }
    }
    Ok(order)
}

impl DependencyClosure<'_> {
    pub fn dropped_tables(&self) -> Result<Vec<(Oid, String)>, Error> {
        let mut tables = Vec::new();
        for object in &self.order {
            if object.class_id == Class::DEF.oid && object.sub_id == 0 {
                let class = self.writer.read.require::<Class>(object.object_id)?;
                if matches!(class.relkind.as_str(), "r" | "p" | "m") {
                    tables.push((class.oid, class.relname));
                }
            }
        }
        Ok(tables)
    }

    // Views outside the dropped schema are discovered through their
    // sources. Visit newer objects first and reverse the postorder, so a
    // view shared by two sources is reported once, after the later one.
    fn order_external_views<'b>(
        &self, order: &mut Vec<&'b ObjectAddress>, roots: &[ObjectAddress],
    ) -> Result<(), Error> {
        let read = self.writer.read;
        let mut external = BTreeSet::new();
        let mut users = BTreeMap::<ObjectAddress, BTreeSet<&ObjectAddress>>::new();
        for &object in order.iter() {
            if object.class_id != Class::DEF.oid || object.sub_id != 0 {
                continue;
            }
            let class = read.require::<Class>(object.object_id)?;
            if !matches!(class.relkind.as_str(), "v" | "m")
                || roots.iter().any(|r| r.class_id == Namespace::DEF.oid && r.object_id == class.relnamespace)
            {
                continue;
            }
            let rule = read.select_rule(&class)?;
            for dep in read.outgoing(ObjectAddress::rule(rule.oid))? {
                let edge = dep.edge()?;
                let source = edge.referenced.parent();
                if edge.kind == DependencyKind::Normal && self.selected.contains(&source) {
                    external.insert(*object);
                    users.entry(source).or_default().insert(object);
                }
            }
        }
        if external.is_empty() {
            return Ok(());
        }
        let mut visited = BTreeSet::new();
        let mut stack: Vec<_> = order.iter().copied().filter(|o| !external.contains(o))
            .map(|o| (o, false)).collect();
        let mut result = Vec::with_capacity(order.len());
        while let Some((object, done)) = stack.pop() {
            if done {
                result.push(object);
            } else if visited.insert(*object) {
                stack.push((object, true));
                if let Some(views) = users.get(object) {
                    stack.extend(views.iter().map(|&view| (view, false)));
                }
            }
        }
        if result.len() == order.len() {
            result.reverse();
            *order = result;
        }
        Ok(())
    }

    /// Ordinary children are normal dependencies. Partition members are
    /// automatic dependencies and do not generate a DROP CASCADE notice.
    pub fn cascade_notices(
        &self,
        roots: &[ObjectAddress],
        path: crate::SearchPath<'_>,
    ) -> Result<Vec<String>, Error> {
        let mut tables = Vec::new();
        let read = self.writer.read;
        let resolver = read.resolver().with_search_path(path);
        for &root in roots {
            // Report the users being cascaded, excluding explicit targets.
            // Relation-internal objects disappear with their containing table.
            let hidden = |id: ObjectAddress| if root.class_id == TypeDefinition::DEF.oid {
                roots.contains(&id)
            } else {
                self.selected.contains(&id)
            };
            for dependent in drop_dependents(read, root, path, &hidden)? {
                if !tables.contains(&dependent.object) {
                    tables.push(dependent.object);
                }
            }
        }
        // RESTRICT describes direct dependencies. CASCADE also reports
        // objects reached through a chain of derived domain types.
        if roots.iter().any(|root| root.class_id == TypeDefinition::DEF.oid) {
            for id in self.order.iter().rev() {
                if id.class_id != TypeDefinition::DEF.oid || roots.contains(id) {
                    continue;
                }
                let ty = read.require::<TypeDefinition>(id.object_id)?;
                if ty.typtype != "d" { continue; }
                let label = format!("type {}", resolver.format_type(ty.oid, None)?);
                let Some(parent) = tables.iter().position(|name| name == &label) else { continue };
                let mut pos = parent + 1;
                for user in resolver.type_dependents_except(ty.oid, &|object| roots.contains(&object))? {
                    if !tables.contains(&user.object) {
                        tables.insert(pos, user.object);
                        pos += 1;
                    }
                }
            }
        }
        let dropping_schema = roots.iter().any(|r| r.class_id == Namespace::DEF.oid);
        // Deletion is topological. Namespace members are reported in
        // creation order, independently of their catalog's class OID.
        let dropping_extension = roots.iter().any(|r| r.class_id == Extension::DEF.oid);
        let mut order: Vec<_> = self.order.iter().rev().collect();
        if dropping_schema || dropping_extension {
            // Walk roots backwards, then use creation order within a namespace.
            // Resolve each object's namespace once before sorting.
            let mut ranks = Vec::new();
            if dropping_schema && roots.len() > 1 {
                ranks.reserve(order.len());
                for &object in &order {
                    let mut rank = roots.len();
                    for dep in read.outgoing(*object)? {
                        if dep.refclassid == Namespace::DEF.oid {
                            rank = roots.iter().rev().position(|r| r.object_id == dep.refobjid)
                                .unwrap_or(roots.len());
                            break;
                        }
                    }
                    ranks.push(rank);
                }
            }
            let positions = query::permutation::stable_order(order.len(), &mut |a, b| {
                ranks.get(a).cmp(&ranks.get(b))
                    .then_with(|| order[a].object_id.cmp(&order[b].object_id))
            });
            query::permutation::apply(positions, |a, b| order.swap(a, b));
        }
        if dropping_schema || roots.iter().all(|r| r.class_id == Class::DEF.oid && r.sub_id == 0) {
            self.order_external_views(&mut order, roots)?;
        }
        for object in order {
            if roots.contains(object) { continue; }
            if object.class_id == Constraint::DEF.oid {
                let key = read.require::<Constraint>(object.object_id)?;
                if key.contypid != Oid::INVALID {
                    continue;
                }
                if self.selected.contains(&ObjectAddress::relation(key.conrelid)) {
                    continue;
                }
                for dep in read.outgoing(*object)? {
                    let edge = dep.edge()?;
                    if edge.kind == DependencyKind::Normal && edge.referenced.sub_id > 0
                        && roots.contains(&edge.referenced)
                    {
                        let table = resolver.relation_label(key.conrelid)?.ok_or(Error::InvalidCatalog)?;
                        tables.push(format!("constraint {} on table {table}", quote(key.conname)));
                        break;
                    }
                }
            }
            if let Some(kind) = SupportKind::from_class(object.class_id) {
                tables.push(kind.describe(read, object.object_id)?);
            }
            if object.class_id == ForeignServer::DEF.oid {
                let server = read.require::<ForeignServer>(object.object_id)?;
                tables.push(format!("server {}", quote(server.srvname)));
            }
            if dropping_schema && object.class_id == Statistics::DEF.oid {
                let stats = read.require::<Statistics>(object.object_id)?;
                if !self.selected.contains(&ObjectAddress::relation(stats.stxrelid)) {
                    let schema = read.require::<Namespace>(stats.stxnamespace)?;
                    tables.push(format!("statistics object {}.{}", quote(schema.nspname), quote(stats.stxname)));
                }
            }
            if dropping_schema && object.class_id == Operator::DEF.oid {
                tables.push(resolver.operator_label(object.object_id)?);
            }
            if dropping_schema && object.class_id == OperatorFamily::DEF.oid {
                if read.outgoing(*object)?.iter().any(|dep| dep.deptype == "e") {
                    continue;
                }
                let family = read.require::<OperatorFamily>(object.object_id)?;
                let schema = read.require::<Namespace>(family.opfnamespace)?;
                let method = crate::IndexMethod::from_oid(family.opfmethod)?;
                tables.push(format!("operator family {}.{} for access method {}",
                    quote(schema.nspname), quote(family.opfname), method.name()));
            }
            if dropping_schema && object.class_id == Extension::DEF.oid {
                let module = read.require::<Extension>(object.object_id)?;
                tables.push(format!("extension {}", quote(module.extname)));
            }
            if object.class_id == DefaultExpr::DEF.oid {
                let value = read.require::<DefaultExpr>(object.object_id)?;
                if !self.selected.contains(&ObjectAddress::relation(value.adrelid))
                    && !roots.contains(&ObjectAddress::column(value.adrelid, value.adnum)?)
                {
                    let label = resolver.default_label(&value)?;
                    if !tables.contains(&label) { tables.push(label); }
                }
            }
            if object.class_id == Proc::DEF.oid && (dropping_schema || roots.iter().any(|r| r.class_id == Class::DEF.oid)) {
                if read.outgoing(*object)?.iter().any(|dep| dep.deptype == "e") {
                    continue;
                }
                let proc = read.require::<Proc>(object.object_id)?;
                let args = proc.proargtypes.split_ascii_whitespace().map(|s| {
                    let oid = s.parse().map_err(|_| Error::InvalidCatalog)?;
                    resolver.format_type(Oid(oid), None)
                }).collect::<Result<Vec<_>, Error>>()?;
                let label = format!("function {}({})", resolver.function_label(proc.oid)?, args.join(","));
                if !tables.contains(&label) { tables.push(label); }
            }
            if dropping_schema && object.class_id == TypeDefinition::DEF.oid {
                let ty = read.require::<TypeDefinition>(object.object_id)?;
                if ty.is_declared_scalar() {
                    tables.push(format!("type {}", resolver.format_type(ty.oid, None)?));
                }
            }
            if object.class_id == Rewrite::DEF.oid {
                let rule = self.writer.read.require::<Rewrite>(object.object_id)?;
                if rule.is_write_rule() && !self.selected.contains(&ObjectAddress::relation(rule.ev_class)) {
                    let label = rule.description(read)?;
                    if !tables.contains(&label) { tables.push(label); }
                }
            }
            if object.class_id != Class::DEF.oid || object.sub_id != 0 {
                continue;
            }
            let row = self.writer.read.require::<Class>(object.object_id)?;
            let kind = match row.relkind.as_str() {
                "f" => "foreign table",
                "r" | "p" if row.relispartition == 0 => "table",
                "i" if dropping_extension
                    && !self.selected.contains(&ObjectAddress::relation(read.require::<IndexEntry>(row.oid)?.indrelid)) => "index",
                // Include indirect views as well as the first layer. The
                // closure contains each relation once, even for joins.
                "v" => "view",
                "m" => "materialized view",
                "c" if dropping_schema => "type",
                "S" if dropping_schema => {
                    if read.outgoing(*object)?.iter().any(|edge| {
                        edge.refclassid == Class::DEF.oid && self.selected.contains(&ObjectAddress::relation(edge.refobjid))
                    }) { continue; }
                    "sequence"
                }
                _ => continue,
            };
            let label = resolver.relation_label(row.oid)?.ok_or(Error::InvalidCatalog)?;
            let item = format!("{kind} {label}");
            if !tables.contains(&item) {
                tables.push(item);
            }
        }
        Ok(tables)
    }

    /// Subobjects discovered by CASCADE need a revision on their owner.
    /// The caller already publishes revisions for explicit DROP COLUMN roots.
    pub fn table_revisions(
        &self,
        catalog: &CatalogEdit<'_>,
        locked: &[TableEdit],
    ) -> Result<Vec<(TableEdit, TableChange<'static>)>, Error> {
        let columns = self
            .order
            .iter()
            .chain(&self.cleared_defaults)
            .filter(|object| object.class_id == Class::DEF.oid && object.sub_id != 0)
            .map(|object| object.object_id)
            .chain(self.constraint_owners.iter().copied())
            .collect::<BTreeSet<_>>();
        let affected = columns.union(&self.revised_owners).copied()
            // The caller already owns the ALTER plans of explicit targets,
            // including partitioned parents with no physical TableEdit.
            .filter(|oid| {
                !self.explicit_owners.contains(oid)
                    && !locked.iter().any(|edit| edit.table.oid == *oid)
            })
            .collect::<BTreeSet<_>>();
        let r = self.writer.read;
        let mut revisions = Vec::new();
        for id in affected {
            let class = r.require::<Class>(id)?;
            let ns = r.require::<Namespace>(class.relnamespace)?;
            let name = TableName {
                schema: &ns.nspname,
                table: &class.relname,
            };
            // Index partitions removed with their parent change the write
            // descriptor only. Metadata-only parents are refreshed in apply.
            if !columns.contains(&id) {
                if class.relkind == "p" {
                    catalog.lock_parent(name)?;
                } else {
                    let mut edit = self.dependent_table(catalog, name, id)?;
                    edit.advance_revision()?;
                    revisions.push((edit, TableChange::Storage));
                }
                continue;
            }
            // A domain used by a non-key column can disappear without
            // retiring the partition tree. Publish the metadata-only layout
            // for each parent alongside the physical leaf revisions.
            let inherited = if class.relispartition != 0 {
                let owner = r.partition_link(id)?.inhparent;
                self.order
                    .iter()
                    .any(|a| a.class_id == Class::DEF.oid && a.object_id == owner && a.sub_id != 0)
            } else {
                false
            };
            if class.relkind == "p" {
                let mut parent = catalog.lock_parent(name)?;
                if parent.parent.oid != id {
                    return Err(Error::InvalidCatalog);
                }
                parent.inherited = inherited;
                let mut schema = parent.schema.clone();
                schema.generation = schema.generation.checked_add(1).ok_or(Error::IdExhausted)?;
                self.apply_column_drops(id, &mut schema)?;
                catalog.stage_parent_columns(&parent, &schema, &[])?;
                continue;
            }
            if class.relkind != "r" {
                return Err(Error::DependentObjects);
            }
            let mut edit = self.dependent_table(catalog, name, id)?;
            edit.inherited = inherited;
            let mut schema = edit.table.schema.clone();
            schema.generation = schema.generation.checked_add(1).ok_or(Error::IdExhausted)?;
            self.apply_column_drops(id, &mut schema)?;
            edit.revise(&schema)?;
            revisions.push((edit, TableChange::Columns {
                not_null: &[],
                primary_name: None,
                primary_include: &[],
            }));
        }
        Ok(revisions)
    }

    /// A CASCADE can reach another column of a table already being
    /// altered, for example the owner of a generation expression.
    pub fn apply_column_drops(&self, oid: Oid, schema: &mut VersionedColumns) -> Result<(), Error> {
        for (i, column) in schema
            .columns
            .iter_mut()
            .filter(|c| c.definition.visible)
            .enumerate()
        {
            let address = ObjectAddress::column(oid, (i + 1).try_into()?)?;
            if self.selected.contains(&address) && column.lifetime.dropped.is_none() {
                if column.definition.key_position != 0 {
                    return Err(Error::DependentObjects);
                }
                column.lifetime.dropped = Some(schema.generation);
            } else if self.cleared_defaults.contains(&address) {
                if column.definition.generated {
                    return Err(Error::InvalidCatalog);
                }
                let storage = &mut column.definition.storage;
                storage.has_current_default = false;
                storage.current_default_is_expression = false;
                storage.current_default.clear();
            }
        }
        Ok(())
    }

    pub fn drops_table(&self, edit: &TableEdit) -> bool {
        self.selected
            .contains(&ObjectAddress::relation(edit.before.oid))
    }

    pub fn drops_clustered_primary(&self, edit: &TableEdit) -> bool {
        edit.table.primary_index_oid.is_some_and(|id| self.selected.contains(&ObjectAddress::relation(id)))
    }

    /// The graph determines which secondary roots leave a surviving table.
    pub fn detach_indexes(&self, edit: &mut TableEdit) -> Vec<TabletId> {
        edit.table
            .indexes
            .extract_if(.., |index| {
                self.selected.contains(&ObjectAddress::relation(index.oid))
            })
            .map(|index| index.tablet)
            .collect()
    }

    /// Only whole ordinary tables retire a base tablet. Secondary tablets
    /// follow the locked table descriptor, including on a schema cascade.
    pub fn retire_additional_tables(
        &self,
        catalog: &CatalogEdit<'_>,
        locked: &[TableEdit],
        retired: &mut Vec<TabletId>,
    ) -> Result<(), Error> {
        let read = self.writer.read;
        let known: BTreeSet<_> = locked
            .iter()
            .map(|e| e.before.oid)
            .chain(
                locked
                    .iter()
                    .flat_map(|e| e.table.indexes.iter().map(|idx| idx.oid)),
            )
            .collect();
        let mut tables = Vec::new();
        for object in &self.order {
            if object.class_id == Class::DEF.oid
                && object.sub_id == 0
                && !known.contains(&object.object_id)
            {
                let relation = read.require::<Class>(object.object_id)?;
                match relation.relkind.as_str() {
                    "r" | "m" => {
                        let ns = read.require::<Namespace>(relation.relnamespace)?;
                        tables.push((ns.nspname, relation.relname, relation.oid));
                    }
                    "S" | "v" | "c" | "p" | "I" | "t" | "f" => {}
                    "i" => {
                        // Standalone secondary indexes must have a locked owner.
                        // A schema cascade also covers the owner in this plan.
                        let index = read.require::<IndexEntry>(relation.oid)?;
                        if !known.contains(&index.indrelid)
                            && !self.revised_owners.contains(&index.indrelid)
                            && !self
                                .selected
                                .contains(&ObjectAddress::relation(index.indrelid))
                        {
                            return Err(Error::InvalidCatalog);
                        }
                    }
                    _ => return Err(Error::InvalidCatalog),
                }
            }
        }
        tables.sort_unstable();
        for (schema, table, oid) in tables {
            let edit = self.dependent_table(catalog, TableName { schema: &schema, table: &table }, oid)?;
            retired.extend(edit.table().tablets());
        }
        Ok(())
    }

    fn dependent_table(&self, catalog: &CatalogEdit<'_>, name: TableName<'_>, oid: Oid) -> Result<TableEdit, Error> {
        let class = catalog.lock_checked(name, &["r", "m"], catalog_storage::ObjectLockMode::AccessExclusive, |_| Ok(()))?;
        if class.oid != oid {
            return Err(Error::Transaction(error::transaction::Failure::StaleSchema));
        }
        catalog.open_locked(class, name.schema)
    }

    pub fn apply(self) -> Result<(), Error> {
        let mut parents = BTreeMap::new();
        let mut indexed = BTreeSet::new();
        let mut removed_checks = BTreeMap::<Oid, i64>::new();
        for object in &self.order {
            if object.class_id == Constraint::DEF.oid {
                let c = self.writer.read.require::<Constraint>(object.object_id)?;
                if c.contype == "c" && c.conrelid != Oid::INVALID && !self.selected.contains(&ObjectAddress::relation(c.conrelid)) {
                    *removed_checks.entry(c.conrelid).or_default() += 1;
                }
                continue;
            }
            if object.class_id != Class::DEF.oid || object.sub_id != 0 {
                continue;
            }
            let class = self.writer.read.require::<Class>(object.object_id)?;
            if class.relkind == "I" {
                let owner = self.writer.read.require::<IndexEntry>(class.oid)?.indrelid;
                if !self.selected.contains(&ObjectAddress::relation(owner)) {
                    indexed.insert(owner);
                }
            }
            if class.relispartition == 0 {
                if class.relkind == "r" {
                    for link in self.writer.read.inheritance_links(object.object_id)? {
                        self.writer.remove(&link)?;
                    }
                }
                continue;
            }
            let Some(link) = self.writer.read.get::<Inheritance>(Inheritance::key(object.object_id,1))? else {
                continue;
            };
            self.writer.remove(&link)?;
            if matches!(class.relkind.as_str(), "i" | "I") {
                continue;
            }
            if !self
                .selected
                .contains(&ObjectAddress::relation(link.inhparent))
            {
                parents
                    .entry(link.inhparent)
                    .or_insert_with(Vec::new)
                    .push(link.inhrelid);
            }
        }
        for (id, removed) in parents {
            // DROP does not have DETACH's row-validation phase. Do not
            // discard keys still protected by a surviving logical FK.
            let read = self.writer.read;
            let parent = read.require::<Class>(id)?;
            for ancestor in std::iter::once(parent.clone()).chain(read.partition_parents(&parent)?) {
                for fk in read.children::<Constraint>(Oid(5003), ancestor.oid)? {
                    if !self.selected.contains(&ObjectAddress::constraint(fk.oid)) {
                        return Err(Error::UnsupportedConstraint);
                    }
                }
            }
            self.writer.remove_members(id, &removed)?;
        }
        for object in self.order {
            self.writer.remove_object(object)?;
        }
        if !indexed.is_empty() || !removed_checks.is_empty() {
            let snapshot = self.writer.tx.view()?;
            let reader = Reader { snapshot: snapshot.as_ref(), ..self.writer.read };
            for id in indexed.iter().copied().chain(removed_checks.keys().copied().filter(|id| !indexed.contains(id))) {
                let before = reader.require::<Class>(id)?;
                let mut next = before.clone();
                if let Some(count) = removed_checks.get(&id) {
                    next.relchecks -= count;
                    if next.relchecks < 0 {
                        return Err(Error::InvalidCatalog);
                    }
                }
                if indexed.contains(&id) {
                    next.relhasindex = (!reader.children::<IndexEntry>(Oid(2678), id)?.is_empty()).into();
                    next._revision = before._revision.checked_add(1).ok_or(Error::IdExhausted)?;
                }
                self.writer.change(Some(&before), Some(&next))?;
            }
        }
        Ok(())
    }
}

impl Writer<'_> {
    pub(super) fn remove_object(self, object: ObjectAddress) -> Result<(), Error> {
        let ObjectAddress {
            class_id: classid,
            object_id: oid,
            ..
        } = object;
        for dep in self.read.outgoing(object)? {
            self.remove(&dep)?;
        }
        if classid == Class::DEF.oid || classid == Constraint::DEF.oid
            || classid == Statistics::DEF.oid || classid == Trigger::DEF.oid
            || classid == Proc::DEF.oid || classid == TypeDefinition::DEF.oid {
            self.remove_comments(object)?;
        }
        if object.sub_id != 0 {
            // The table revision publishes the pg_attribute tombstone.
            return Ok(());
        }
        if let Some(kind) = SupportKind::from_class(classid) {
            return kind.remove(self, oid);
        }
        match classid {
            id if id == Class::DEF.oid => {
                let class = self.read.require::<Class>(oid)?;
                if class.relkind == "f" {
                    self.remove(&self.read.require::<ForeignTable>(oid)?)?;
                }
                if class.relkind == "S" {
                    self.tx.remove_sequence(class.sequence_key(self.read.db)?)?;
                    self.remove(&self.read.require::<Sequence>(oid)?)?;
                }
                if class.relkind == "p" {
                    self.remove(&self.read.require::<Partitioned>(oid)?)?;
                }
                if matches!(class.relkind.as_str(), "i" | "I") {
                    self.remove(&self.read.require::<IndexEntry>(oid)?)?;
                }
                for attr in self.read.all_attributes(oid)? {
                    if let Some(stats) = self.read.get::<Statistic>(attr._key)? {
                        self.remove(&stats)?;
                    }
                    self.remove_column_acl(&attr)?;
                    self.remove(&attr)?;
                }
                self.remove_acl(&class)?;
                self.change_owned(Some(&class), None)?;
            }
            id if id == Rewrite::DEF.oid => {
                let rule = self.read.require::<Rewrite>(oid)?;
                self.remove(&rule)?;
                if rule.is_write_rule() {
                    if let Some(owner) = self.read.get::<Class>(rule.ev_class)? {
                        if owner.relkind != "v" && !self.read.children::<Rewrite>(Oid(2693), owner.oid)?
                            .iter().any(|r| r.oid != rule.oid) {
                            let mut next = owner.clone();
                            next.relhasrules = 0;
                            self.change(Some(&owner), Some(&next))?;
                        }
                    }
                    self.invalidate_relation(rule.ev_class)?;
                }
            }
            id if id == Namespace::DEF.oid => {
                let ns = self.read.require::<Namespace>(oid)?;
                self.remove_acl(&ns)?;
                self.change_owned(Some(&ns), None)?;
            }
            id if id == Cast::DEF.oid => self.remove(&self.read.require::<Cast>(oid)?)?,
            id if id == Operator::DEF.oid => {
                let op = self.read.require::<Operator>(oid)?;
                if op.oprnegate != Oid::INVALID {
                    let peer = self.read.require::<Operator>(op.oprnegate)?;
                    self.change(Some(&peer), Some(&Operator { oprnegate: Oid::INVALID, ..peer.clone() }))?;
                }
                self.change_owned(Some(&op), None)?;
            }
            id if id == OperatorClass::DEF.oid => self.remove(&self.read.require::<OperatorClass>(oid)?)?,
            id if id == OperatorFamily::DEF.oid => self.remove(&self.read.require::<OperatorFamily>(oid)?)?,
            id if id == AccessProcedure::DEF.oid => self.remove(&self.read.require::<AccessProcedure>(oid)?)?,
            id if id == AccessOperator::DEF.oid => self.remove(&self.read.require::<AccessOperator>(oid)?)?,
            id if id == Statistics::DEF.oid => {
                self.remove_statistics_data(oid)?;
                self.change_owned(Some(&self.read.require::<Statistics>(oid)?), None)?;
            }
            id if id == ForeignServer::DEF.oid => self.change_owned(Some(&self.read.require::<ForeignServer>(oid)?), None)?,
            id if id == ForeignDataWrapper::DEF.oid => self.change_owned(Some(&self.read.require::<ForeignDataWrapper>(oid)?), None)?,
            id if id == Language::DEF.oid => {
                let language = self.read.require::<Language>(oid)?;
                self.remove_acl(&language)?;
                self.remove(&language)?;
            }
            id if id == Extension::DEF.oid => self.change_owned(Some(&self.read.require::<Extension>(oid)?), None)?,
            id if id == Publication::DEF.oid => self.change_owned(Some(&self.read.require::<Publication>(oid)?), None)?,
            id if id == PublicationRelation::DEF.oid => self.remove(&self.read.require::<PublicationRelation>(oid)?)?,
            id if id == PublicationNamespace::DEF.oid => self.remove(&self.read.require::<PublicationNamespace>(oid)?)?,
            id if id == Policy::DEF.oid => {
                for dep in self.read.all::<SharedDependency>()? {
                    if dep.dbid == Oid(self.read.db.0) && dep.classid == id && dep.objid == oid {
                        self.remove(&dep)?;
                    }
                }
                self.remove(&self.read.require::<Policy>(oid)?)?;
            }
            id if id == Trigger::DEF.oid => self.remove(&self.read.require::<Trigger>(oid)?)?,
            id if id == LargeObject::DEF.oid => {
                let row = self.read.require::<LargeObjectMetadata>(oid)?;
                for page in self.read.large_object_pages(oid)? {
                    self.remove(&page)?;
                }
                self.remove_acl(&row)?;
                self.change_owned(Some(&row), None)?;
            }
            id if id == Proc::DEF.oid => {
                let row = self.read.require::<Proc>(oid)?;
                if row.prokind == sql_types::postgres::routines::ProcedureKind::Aggregate {
                    self.remove(&self.read.require::<Aggregate>(oid)?)?;
                }
                self.remove_acl(&row)?;
                self.change_owned(Some(&row), None)?;
            }
            id if id == DefaultAcl::DEF.oid => {
                let row = self.read.require::<DefaultAcl>(oid)?;
                self.remove_acl(&row)?;
                self.change_owned(Some(&row), None)?;
            }
            id if id == TypeDefinition::DEF.oid => {
                let ty = self.read.require::<TypeDefinition>(oid)?;
                if ty.typtype == "r" {
                    self.remove(&self.read.require::<RangeDefinition>(oid)?)?;
                }
                if ty.typtype == "e" {
                    for label in self.read.children::<EnumMember>(Oid(3503), oid)? {
                        self.remove(&label)?;
                    }
                }
                self.remove_acl(&ty)?;
                self.change_owned(Some(&ty), None)?;
            }
            id if id == DefaultExpr::DEF.oid => {
                self.remove(&self.read.require::<DefaultExpr>(oid)?)?
            }
            id if id == Constraint::DEF.oid => {
                self.remove(&self.read.require::<Constraint>(oid)?)?
            }
            _ => return Err(Error::InvalidCatalog),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DependencyKind::{Auto, Internal, Normal};
    use DropBehavior::{Cascade, Restrict};

    // These graph shapes require object kinds that SQL cannot create yet.
    fn plan(
        roots: &[ObjectAddress],
        behavior: DropBehavior,
        edges: &[(ObjectAddress, ObjectAddress, DependencyKind)],
    ) -> Result<Vec<ObjectAddress>, Error> {
        let roots = roots.iter().map(|&root| (root, behavior)).collect();
        deletion_order(&roots, |address, direction| {
            Ok(edges
                .iter()
                .filter_map(|&(dependent, referenced, kind)| {
                    let target = match direction {
                        Direction::Incoming => referenced,
                        Direction::Outgoing => dependent,
                    };
                    address.includes(target).then_some(DependencyEdge {
                        dependent,
                        referenced,
                        kind,
                    })
                })
                .collect())
        })
    }

    #[test]
    fn restrict_checks_the_union_before_deciding_which_edges_block() {
        let a = ObjectAddress::relation(Oid(1));
        let b = ObjectAddress::relation(Oid(2));
        let c = ObjectAddress::constraint(Oid(1));
        let edges = [(c, a, Normal), (c, b, Auto)];
        assert!(matches!(
            plan(&[a], Restrict, &edges),
            Err(Error::DependentObjects)
        ));
        for roots in [&[a, b, a], &[b, a, b]] {
            let order = plan(roots, Restrict, &edges).unwrap();
            assert_eq!(order.len(), 3);
            assert_eq!(order[0], c);
        }
        assert_eq!(plan(&[c, a], Restrict, &edges).unwrap(), [c, a]);
    }

    #[test]
    fn internal_component_redirects_indirect_cascade_to_its_owner() {
        let source = ObjectAddress::relation(Oid(1));
        let owner = ObjectAddress::constraint(Oid(2));
        let part = ObjectAddress::relation(Oid(3));
        let edges = [(part, owner, Internal), (part, source, Normal)];
        assert!(matches!(
            plan(&[part], Cascade, &edges),
            Err(Error::DependentObjects)
        ));
        assert_eq!(
            plan(&[part, owner], Restrict, &edges).unwrap(),
            [part, owner]
        );
        let order = plan(&[source], Cascade, &edges).unwrap();
        assert_eq!(order, [part, owner, source]);
    }

    #[test]
    fn whole_object_subsumes_a_previously_selected_column() {
        let table = ObjectAddress::relation(Oid(4));
        let first = ObjectAddress::column(Oid(4), 1).unwrap();
        let second = ObjectAddress::column(Oid(4), 2).unwrap();
        let a = ObjectAddress::default_expr(Oid(5));
        let b = ObjectAddress::constraint(Oid(6));
        let edges = [(a, first, Auto), (b, second, Auto)];
        assert_eq!(plan(&[first], Restrict, &edges).unwrap(), [a, first]);
        let order = plan(&[first, table], Restrict, &edges).unwrap();
        assert_eq!(order.len(), 3);
        assert_eq!(order[2], table);
        assert!(order.contains(&a) && order.contains(&b));
    }

    #[test]
    fn cycles_terminate_without_deleting_any_member_twice() {
        let a = ObjectAddress::relation(Oid(9));
        let b = ObjectAddress::row_type(Oid(9));
        let edges = [(b, a, Internal), (a, b, Normal)];
        let order = plan(&[a], Restrict, &edges).unwrap();
        assert_eq!(order.len(), 2);
        assert!(order.contains(&a) && order.contains(&b));
    }
}

impl CatalogEdit<'_> {
    // The object and (for DROP) its incoming dependencies must still
    // match our planning snapshot once the lock has been acquired.
    pub(super) fn lock_record<T: Record<Key = Oid> + PartialEq>(
        &self, row: &T, kind: catalog_storage::ObjectLockKind, mode: catalog_storage::ObjectLockMode,
    ) -> Result<(), Error> {
        let address = ObjectAddress::whole(T::DEF.oid, row.key());
        self.lock_and_recheck(address, kind, mode, &|current| {
            Ok(current.get::<T>(address.object_id)?.as_ref() == Some(row))
        })
    }

    fn lock_and_recheck(
        &self,
        address: ObjectAddress,
        kind: catalog_storage::ObjectLockKind,
        mode: catalog_storage::ObjectLockMode,
        unchanged: &dyn Fn(Reader<'_>) -> Result<bool, Error>,
    ) -> Result<(), Error> {
        let original = self.writer().read;
        let object = catalog_storage::LockObject {
            kind,
            id: original.db.lock_key(address.object_id)?,
        };
        self.tx.lock(object, mode, false)?;
        let snapshot = self.tx.view()?;
        if snapshot.version() == original.snapshot.version() {
            return Ok(());
        }

        let current = self.catalog.local(snapshot.as_ref());
        if !unchanged(current)? {
            return Err(Error::Transaction(error::transaction::Failure::StaleSchema));
        }
        if mode == catalog_storage::ObjectLockMode::AccessExclusive {
            let changed = if address.class_id == TypeDefinition::DEF.oid {
                original.type_references(address.object_id)? != current.type_references(address.object_id)?
            } else {
                original.incoming(address)? != current.incoming(address)?
            };
            if changed {
                return Err(Error::Transaction(error::transaction::Failure::StaleSchema));
            }
        }
        Ok(())
    }
}
