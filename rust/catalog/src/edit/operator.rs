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
use catalog_storage::{ObjectLockKind, ObjectLockMode};

impl Operator {
    pub(crate) fn address(&self) -> ObjectAddress {
        ObjectAddress::whole(Self::DEF.oid, self.oid)
    }

    pub(crate) fn references(&self) -> std::collections::BTreeSet<ObjectAddress> {
        let mut refs = std::collections::BTreeSet::from([
            ObjectAddress::namespace(self.oprnamespace),
            ObjectAddress::procedure(self.oprcode),
        ]);
        refs.extend(
            [self.oprleft, self.oprright, self.oprresult]
                .into_iter()
                .filter(|&id| id >= Oid(FIRST))
                .map(ObjectAddress::row_type),
        );
        refs
    }

    pub(crate) fn accepts(&self, p: &Proc) -> bool {
        use sql_types::postgres::builtins::procedure;
        p.user_defined()
            && (self.oprrest == Oid::INVALID || (self.oprresult == Oid::BOOL
                && matches!(self.oprrest, procedure::SCALARLTSEL | procedure::SCALARGTSEL
                    | procedure::SCALARLESEL | procedure::SCALARGESEL)))
            && p.proretset == 0
            && p.prorettype == self.oprresult
            && p.prokind == sql_types::postgres::routines::ProcedureKind::Function
            && if self.oprleft == Oid::INVALID {
                self.oprkind == "l" && p.proargtypes == self.oprright.to_string()
            } else {
                self.oprkind == "b" && p.proargtypes == format!("{} {}", self.oprleft, self.oprright)
            }
    }

    fn ensure_free(&self, r: Reader<'_>) -> Result<(), Error> {
        let key = operator_key(
            &self.oprname,
            self.oprleft,
            self.oprright,
            self.oprnamespace,
        );
        if r.lookup::<Self>(Oid(2689), &key)?.is_some() {
            return Err(Error::MemberExists("operator", self.oprname.clone()));
        }
        Ok(())
    }
}

impl CatalogEdit<'_> {
    pub fn stage_operator(
        &self,
        name: TableName<'_>,
        left: Oid,
        right: Oid,
        function: Oid,
        restrict: Oid,
    ) -> Result<(), Error> {
        check_name(name.table)?;
        let w = self.writer();
        let ns = self.creation_namespace(w.read, name.schema)?;
        self.lock_procedure(function, ObjectLockMode::AccessShare)?;
        let p = w.read.require::<Proc>(function)?;
        let op = Operator {
            oid: w.oid()?,
            oprname: name.table.into(),
            oprnamespace: ns.oid,
            oprowner: self.actor,
            oprkind: if left == Oid::INVALID { "l" } else { "b" }.into(),
            oprleft: left,
            oprright: right,
            oprcode: function,
            oprrest: restrict,
            oprresult: p.prorettype,
        };
        if !op.accepts(&p) {
            return Err(Error::UnsupportedConstraint);
        }
        self.lock_column_types(None, [left, right, p.prorettype].into_iter().collect())?;
        op.ensure_free(w.read)?;
        w.pin_owner(self.actor)?;
        w.change_owned(None, Some(&op))?;
        for target in op.references() {
            w.record_dependency(op.address(), target, DependencyKind::Normal)?;
        }
        Ok(())
    }

    pub(super) fn lock_operator(&self, oid: Oid, mode: ObjectLockMode) -> Result<Operator, Error> {
        if oid < Oid(FIRST) {
            return Err(Error::WrongObjectType);
        }
        let op = self.writer().read.require::<Operator>(oid)?;
        self.lock_record(&op, ObjectLockKind::SchemaMember, mode)?;
        Ok(op)
    }

    pub fn operator_for_drop(&self, oid: Oid) -> Result<ObjectAddress, Error> {
        let op = self.lock_operator(oid, ObjectLockMode::AccessExclusive)?;
        if !self.writer().read.role_privilege(self.actor, op.oprowner, "USAGE")? {
            return Err(Error::NotOwner("operator", op.oprname));
        }
        Ok(op.address())
    }

    pub(super) fn transfer_operator(&self, oid: Oid, ns: Oid) -> Result<(), Error> {
        let old = self.lock_operator(oid, ObjectLockMode::AccessExclusive)?;
        if old.oprnamespace == ns {
            return Ok(());
        }
        let w = self.writer();
        let next = Operator {
            oprnamespace: ns,
            ..old.clone()
        };
        next.ensure_free(w.read)?;
        w.transfer_dependency(old.address(), old.oprnamespace, ns)?;
        w.change(Some(&old), Some(&next))
    }
}
