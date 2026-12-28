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

pub struct OperatorOptions<'a> {
    pub restrict: Oid,
    pub commutes: bool,
    pub merges: bool,
    pub hashes: bool,
    pub negator: Option<(&'a str, Option<Oid>)>,
}

impl Operator {
    pub(crate) fn address(&self) -> ObjectAddress {
        ObjectAddress::whole(Self::DEF.oid, self.oid)
    }

    pub(crate) fn references(&self) -> std::collections::BTreeSet<ObjectAddress> {
        let mut refs = std::collections::BTreeSet::from([ObjectAddress::namespace(self.oprnamespace)]);
        if self.oprcode != Oid::INVALID { refs.insert(ObjectAddress::procedure(self.oprcode)); }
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
        (p.user_defined() || procedure::signature(p.oid).is_some_and(|s| !s.support_only))
            && (self.oprrest == Oid::INVALID || (self.oprresult == Oid::BOOL
                && matches!(self.oprrest, procedure::EQSEL | procedure::NEQSEL
                    | procedure::SCALARLTSEL | procedure::SCALARGTSEL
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
        options: OperatorOptions<'_>,
    ) -> Result<(), Error> {
        check_name(name.table)?;
        let w = self.writer();
        let ns = self.creation_namespace(w.read, name.schema)?;
        if function >= Oid(FIRST) {
            self.lock_procedure(function, ObjectLockMode::AccessShare)?;
        }
        let p = w.read.require::<Proc>(function)?;
        let previous = w.read.operator_by_signature(name.table, left, right, ns.oid)?;
        let oid = if let Some(row) = &previous {
            if row.oprcode != Oid::INVALID {
                return Err(Error::MemberExists("operator", name.table.into()));
            }
            self.lock_operator(row.oid, ObjectLockMode::AccessExclusive)?;
            row.oid
        } else { w.oid()? };
        let mut op = Operator {
            oid,
            oprcom: if options.commutes { oid } else { Oid::INVALID },
            oprcanmerge: i64::from(options.merges),
            oprcanhash: i64::from(options.hashes),
            oprnegate: previous.as_ref().map_or(Oid::INVALID, |op| op.oprnegate),
            oprname: name.table.into(),
            oprnamespace: ns.oid,
            oprowner: self.actor,
            oprkind: if left == Oid::INVALID { "l" } else { "b" }.into(),
            oprleft: left,
            oprright: right,
            oprcode: function,
            oprrest: options.restrict,
            oprresult: p.prorettype,
        };
        if !op.accepts(&p) || (options.commutes && left != right)
            || ((options.merges || options.hashes) && left == Oid::INVALID)
            || ((options.merges || options.hashes || options.negator.is_some() || op.oprnegate != Oid::INVALID)
                && p.prorettype != Oid::BOOL)
        {
            return Err(Error::UnsupportedConstraint);
        }
        self.lock_column_types(None, [left, right, p.prorettype].into_iter().collect())?;
        w.pin_owner(self.actor)?;
        if let Some((symbol, resolved)) = options.negator {
            if symbol == name.table && resolved.is_none_or(|peer| peer == oid) {
                return Err(Error::UnsupportedConstraint);
            }
            let peer = match resolved {
                Some(id) => Some(w.read.require::<Operator>(id)?),
                None => w.read.operator_by_signature(symbol, left, right, ns.oid)?,
            };
            if let Some(peer) = peer {
                self.lock_operator(peer.oid, ObjectLockMode::AccessExclusive)?;
                if (peer.oprnegate != Oid::INVALID && peer.oprnegate != oid)
                    || (op.oprnegate != Oid::INVALID && op.oprnegate != peer.oid)
                    || (peer.oprcode != Oid::INVALID && peer.oprresult != Oid::BOOL)
                {
                    return Err(Error::UnsupportedConstraint);
                }
                op.oprnegate = peer.oid;
                if peer.oprnegate != oid {
                    w.change(Some(&peer), Some(&Operator { oprnegate: oid, ..peer.clone() }))?;
                }
            } else {
                if op.oprnegate != Oid::INVALID { return Err(Error::UnsupportedConstraint); }
                // Reserve the signature and stable OID until the reciprocal
                // operator is defined, even if the server restarts in between.
                let shell = Operator {
                    oid: w.oid()?, oprname: symbol.into(), oprcode: Oid::INVALID,
                    oprresult: Oid::INVALID, oprrest: Oid::INVALID, oprnegate: oid, oprcom: Oid::INVALID,
                    oprcanmerge: 0, oprcanhash: 0, ..op.clone()
                };
                op.oprnegate = shell.oid;
                w.change_owned(None, Some(&shell))?;
                for target in shell.references() {
                    w.record_dependency(shell.address(), target, DependencyKind::Normal)?;
                }
            }
        }
        let existing = previous.as_ref().map(Operator::references).unwrap_or_default();
        w.change_owned(previous.as_ref(), Some(&op))?;
        for &target in op.references().difference(&existing) {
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
