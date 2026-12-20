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

//! B-tree members are internal parts of their class. The family, even
//! when created implicitly, survives DROP OPERATOR CLASS.
use super::*;
use crate::IndexMethod;
use catalog_storage::{ObjectLockKind, ObjectLockMode};

pub enum FamilyChange {
    AddOperator { left: Oid, right: Oid, strategy: i64, operator: Oid },
    AddSupport { left: Oid, right: Oid, number: i64, function: Oid },
    DropOperator { left: Oid, right: Oid, strategy: i64 },
}

pub struct OperatorClassDefinition {
    pub family: Option<Oid>,
    pub input: Oid,
    pub default: bool,
    pub method: IndexMethod,
    pub operators: Vec<Oid>,
    pub support: Option<Oid>,
}

impl CatalogEdit<'_> {
    pub(super) fn install_trigram(&self, namespace: Oid, extension: ObjectAddress) -> Result<(), Error> {
        use crate::opclass::{GIN, TRIGRAM_NAME};
        let w = self.writer();
        let key = method_key(GIN, TRIGRAM_NAME, namespace);
        if w.read.lookup::<OperatorClass>(Oid(2686), &key)?.is_some()
            || w.read.lookup::<OperatorFamily>(Oid(2754), &key)?.is_some() {
            return Err(Error::OperatorClassExists(TRIGRAM_NAME.into(), "gin"));
        }
        let family = w.oid()?;
        let class = w.oid()?;
        w.insert(&OperatorFamily {
            oid: family, opfmethod: GIN, opfname: TRIGRAM_NAME.into(),
            opfnamespace: namespace, opfowner: self.actor,
        })?;
        w.insert(&OperatorClass {
            oid: class, opcmethod: GIN, opcname: TRIGRAM_NAME.into(),
            opcnamespace: namespace, opcowner: self.actor,
            opcfamily: family, opcintype: Oid::TEXT, opcdefault: 0, opckeytype: Oid::INT4,
        })?;
        let class = ObjectAddress::opclass(class);
        let family = ObjectAddress::opfamily(family);
        for member in [class, family] {
            w.record_dependency(member, ObjectAddress::namespace(namespace), DependencyKind::Normal)?;
            w.record_dependency(member, extension, DependencyKind::Extension)?;
        }
        w.record_dependency(class, family, DependencyKind::Auto)
    }


    pub(super) fn lock_operator_class(&self, id: Oid, mode: ObjectLockMode) -> Result<(), Error> {
        let class = self
            .writer()
            .read
            .get::<OperatorClass>(id)?
            .ok_or_else(stale)?;
        self.lock_record(&class, ObjectLockKind::OperatorClass, mode)
    }

    pub(super) fn lock_operator_family(&self, id: Oid, mode: ObjectLockMode) -> Result<(), Error> {
        let family = self
            .writer()
            .read
            .get::<OperatorFamily>(id)?
            .ok_or_else(stale)?;
        self.lock_record(&family, ObjectLockKind::OperatorFamily, mode)
    }

    pub fn operator_class_for_drop(&self, id: Oid) -> Result<ObjectAddress, Error> {
        if id < Oid(crate::FIRST) {
            return Err(Error::WrongObjectType);
        }
        self.lock_operator_class(id, ObjectLockMode::AccessExclusive)?;
        Ok(ObjectAddress::opclass(id))
    }

    pub fn operator_family_for_drop(&self, id: Oid) -> Result<ObjectAddress, Error> {
        if id < Oid(crate::FIRST) {
            return Err(Error::WrongObjectType);
        }
        self.lock_operator_family(id, ObjectLockMode::AccessExclusive)?;
        Ok(ObjectAddress::opfamily(id))
    }

    pub(super) fn transfer_operator_class(&self, oid: Oid, ns: Oid) -> Result<(), Error> {
        let object = self.operator_class_for_drop(oid)?;
        let w = self.writer();
        let old = w.read.require::<OperatorClass>(oid)?;
        if old.opcnamespace == ns { return Ok(()); }
        let key = method_key(old.opcmethod, &old.opcname, ns);
        if w.read.lookup::<OperatorClass>(Oid(2686), &key)?.is_some() {
            return Err(Error::OperatorClassExists(old.opcname, IndexMethod::from_oid(old.opcmethod)?.name()));
        }
        let next = OperatorClass { opcnamespace: ns, ..old.clone() };
        w.transfer_dependency(object, old.opcnamespace, ns)?;
        w.change(Some(&old), Some(&next))
    }

    pub(super) fn transfer_operator_family(&self, oid: Oid, ns: Oid) -> Result<(), Error> {
        let object = self.operator_family_for_drop(oid)?;
        let w = self.writer();
        let old = w.read.require::<OperatorFamily>(oid)?;
        if old.opfnamespace == ns { return Ok(()); }
        let key = method_key(old.opfmethod, &old.opfname, ns);
        if w.read.lookup::<OperatorFamily>(Oid(2754), &key)?.is_some() {
            return Err(Error::MemberExists("operator family",old.opfname));
        }
        let next = OperatorFamily { opfnamespace: ns, ..old.clone() };
        w.transfer_dependency(object, old.opfnamespace, ns)?;
        w.change(Some(&old), Some(&next))
    }

    pub fn create_operator_family(&self, name: TableName<'_>, method: IndexMethod) -> Result<(), Error> {
        let w = self.writer();
        check_name(name.table)?;
        let ns = self.creation_namespace(w.read, name.schema)?;
        let key = method_key(method.oid(), name.table, ns.oid);
        if w.read.lookup::<OperatorFamily>(Oid(2754), &key)?.is_some() {
            return Err(Error::MemberExists("operator family", name.table.into()));
        }
        let id = w.oid()?;
        w.insert(&OperatorFamily {
            oid: id, opfname: name.table.into(), opfmethod: method.oid(),
            opfnamespace: ns.oid, opfowner: self.actor,
        })?;
        w.record_dependency(ObjectAddress::opfamily(id), ObjectAddress::namespace(ns.oid), DependencyKind::Normal)
    }

    pub fn alter_operator_family(&self, id: Oid, changes: &[FamilyChange]) -> Result<(), Error> {
        let w = self.writer();
        if id < Oid(crate::FIRST) { return Err(Error::UnsupportedConstraint); }
        self.lock_operator_family(id, ObjectLockMode::AccessExclusive)?;
        let family = w.read.require::<OperatorFamily>(id)?;
        if family.opfmethod != IndexMethod::Btree.oid() { return Err(Error::UnsupportedConstraint); }
        for change in changes {
            let (member, target) = match *change {
                FamilyChange::AddOperator { left, right, strategy, operator } => {
                    let op = if operator >= Oid(crate::FIRST) {
                        self.lock_operator(operator, ObjectLockMode::AccessShare)?
                    } else { w.read.require::<Operator>(operator)? };
                    if !(1..=5).contains(&strategy) || op.oprresult != Oid::BOOL || op.oprleft != left || op.oprright != right {
                        return Err(Error::UnsupportedConstraint);
                    }
                    let oid = w.oid()?;
                    w.insert(&AccessOperator { oid, amopfamily: id, amoplefttype: left,
                        amoprighttype: right, amopstrategy: strategy, amoppurpose: OperatorPurpose::Search,
                        amopopr: operator, amopmethod: family.opfmethod, amopsortfamily: Oid::INVALID })?;
                    (ObjectAddress::whole(AccessOperator::DEF.oid, oid), op.address())
                }
                FamilyChange::AddSupport { left, right, number, function } => {
                    if function >= Oid(crate::FIRST) { self.lock_procedure(function, ObjectLockMode::AccessShare)?; }
                    let proc = w.read.require::<Proc>(function)?;
                    if number != 1 || proc.prorettype != Oid::INT4 || proc.proretset != 0
                        || proc.proargtypes != format!("{left} {right}") {
                        return Err(Error::UnsupportedConstraint);
                    }
                    let oid = w.oid()?;
                    w.insert(&AccessProcedure { oid, amprocfamily: id, amproclefttype: left,
                        amprocrighttype: right, amprocnum: number, amproc: function })?;
                    (ObjectAddress::whole(AccessProcedure::DEF.oid, oid), ObjectAddress::procedure(function))
                }
                FamilyChange::DropOperator { left, right, strategy } => {
                    let key = family_member_key(id, left, right, strategy);
                    let row = w.read.lookup::<AccessOperator>(Oid(2653), &key)?.ok_or(Error::UnsupportedConstraint)?;
                    let object = ObjectAddress::whole(AccessOperator::DEF.oid, row.oid);
                    if w.read.outgoing(object)?.iter().any(|dep| dep.deptype == "i") {
                        return Err(Error::DependentObjects);
                    }
                    w.remove_object(object)?;
                    continue;
                }
            };
            w.record_dependency(member, ObjectAddress::opfamily(id), DependencyKind::Auto)?;
            w.record_dependency(member, target, DependencyKind::Auto)?;
        }
        Ok(())
    }

    pub fn stage_operator_class(
        &self,
        name: TableName<'_>,
        def: OperatorClassDefinition,
    ) -> Result<(), Error> {
        check_name(name.table)?;
        let w = self.writer();
        let ns = self.creation_namespace(w.read, name.schema)?;
        let method = def.method.oid();
        let key = method_key(method, name.table, ns.oid);
        if w.read.lookup::<OperatorClass>(Oid(2686), &key)?.is_some() {
            return Err(Error::OperatorClassExists(name.table.into(), def.method.name()));
        }
        let input = def.input;
        if def.operators.len() != def.method.strategies() {
            return Err(Error::UnsupportedConstraint);
        }
        if input >= Oid(crate::FIRST) {
            self.lock_column_types(None, [input].into_iter().collect())?;
        }
        if def.default {
            let ty = self.bound_type(input)?;
            self.lock_record(&ty, ObjectLockKind::Type, ObjectLockMode::AccessExclusive)?;
            if w.read.all::<OperatorClass>()?.into_iter().any(|c|
                c.opcmethod == method && c.opcintype == input && c.opcdefault != 0) {
                return Err(Error::MemberExists("default operator class", ty.typname));
            }
        }
        let support = if let Some(id) = def.support {
            if id >= Oid(crate::FIRST) {
                self.lock_procedure(id, ObjectLockMode::AccessShare)?;
            }
            let function = w.read.require::<Proc>(id)?;
            if def.method.accepts_hash(input, &function) {
                Some((id, 1))
            } else {
                let valid = match def.method {
                    IndexMethod::Btree => matches!(input, Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::INT4_ARRAY),
                    IndexMethod::Hash => matches!(input, Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::TEXT),
                };
                if !valid || !def.method.accepts_support(input, &function) {
                    return Err(Error::UnsupportedConstraint);
                }
                // Partition routing can run bound expressions without an
                // interpreter, but cannot enter a procedural block.
                if function.prolang == Proc::PLPGSQL {
                    let routine = w.read.resolver().load_function(function)?;
                    if !routine.notices.is_empty() || !matches!(routine.body, query::FunctionBody::Expression(_)) {
                        return Err(Error::UnsupportedConstraint);
                    }
                }
                Some((id, def.method.partition_support(input).0))
            }
        } else if def.method == IndexMethod::Hash {
            None
        } else {
            return Err(Error::UnsupportedConstraint);
        };
        let family = if let Some(id) = def.family {
            if id < Oid(crate::FIRST) { return Err(Error::UnsupportedConstraint); }
            self.lock_operator_family(id, ObjectLockMode::AccessExclusive)?;
            let family = w.read.require::<OperatorFamily>(id)?;
            if family.opfmethod != method { return Err(Error::UnsupportedConstraint); }
            id
        } else if let Some(row) = w.read.lookup::<OperatorFamily>(Oid(2754), &key)? {
            if row.oid < Oid(crate::FIRST) {
                return Err(Error::UnsupportedConstraint);
            }
            self.lock_operator_family(row.oid, ObjectLockMode::AccessExclusive)?;
            row.oid
        } else {
            let oid = w.oid()?;
            w.insert(&OperatorFamily {
                oid,
                opfmethod: method,
                opfname: name.table.into(),
                opfnamespace: ns.oid,
                opfowner: Oid(10),
            })?;
            w.record_dependency(
                ObjectAddress::opfamily(oid),
                ObjectAddress::namespace(ns.oid),
                DependencyKind::Normal,
            )?;
            oid
        };
        let oid = w.oid()?;
        w.insert(&OperatorClass {
            oid,
            opcmethod: method,
            opcname: name.table.into(),
            opcnamespace: ns.oid,
            opcowner: Oid(10),
            opcfamily: family,
            opcintype: input,
            opcdefault: def.default.into(),
            opckeytype: Oid::INVALID,
        })?;
        let owner = ObjectAddress::opclass(oid);
        w.record_dependency(
            owner,
            ObjectAddress::namespace(ns.oid),
            DependencyKind::Normal,
        )?;
        w.record_dependency(owner, ObjectAddress::opfamily(family), DependencyKind::Auto)?;
        if input >= Oid(crate::FIRST) {
            w.record_dependency(owner, ObjectAddress::row_type(input), DependencyKind::Normal)?;
        }
        for (index, op) in def.operators.into_iter().enumerate() {
            let operator = if op >= Oid(crate::FIRST) {
                self.lock_operator(op, ObjectLockMode::AccessShare)?
            } else {
                w.read.require::<Operator>(op)?
            };
            if operator.oprleft != input
                || operator.oprright != input
                || operator.oprresult != Oid::BOOL
            {
                return Err(Error::UnsupportedConstraint);
            }
            let id = w.oid()?;
            if op >= Oid(crate::FIRST) {
                w.record_dependency(ObjectAddress::whole(AccessOperator::DEF.oid, id),
                    operator.address(), DependencyKind::Normal)?;
            }
            w.insert(&AccessOperator {
                oid: id,
                amopfamily: family,
                amoplefttype: input,
                amoprighttype: input,
                amopstrategy: index as i64 + 1,
                amoppurpose: OperatorPurpose::Search,
                amopopr: op,
                amopmethod: method,
                amopsortfamily: Oid::INVALID,
            })?;
            w.record_dependency(
                ObjectAddress::whole(AccessOperator::DEF.oid, id),
                owner,
                DependencyKind::Internal,
            )?;
        }
        let Some((function, support_number)) = support else { return Ok(()); };
        let id = w.oid()?;
        w.insert(&AccessProcedure {
            oid: id,
            amprocfamily: family,
            amproclefttype: input,
            amprocrighttype: input,
            amprocnum: support_number as i64,
            amproc: function,
        })?;
        let support = ObjectAddress::whole(AccessProcedure::DEF.oid, id);
        w.record_dependency(support, owner, DependencyKind::Internal)?;
        w.record_dependency(
            support,
            ObjectAddress::procedure(function),
            DependencyKind::Normal,
        )
    }
}

fn stale() -> Error {
    Error::Transaction(error::transaction::Failure::StaleSchema)
}
