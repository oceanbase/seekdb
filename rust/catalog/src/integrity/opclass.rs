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
use DependencyKind::{Auto, Internal, Normal};
use ObjectAddress as Address;

impl Reader<'_> {
    pub(super) fn verify_operator_classes(self, edges: &mut BTreeSet<DependencyEdge>) -> Result<()> {
        let first = Oid(FIRST);
        let mut consume = |dependent, referenced, kind| {
            ensure(edges.remove(&DependencyEdge {
                dependent,
                referenced,
                kind,
            }))
        };
        for op in self.all::<Operator>()?.into_iter().filter(|op| op.oid >= first) {
            self.verify_owner(&op)?;
            self.require::<Namespace>(op.oprnamespace)?;
            if op.oprcode == Oid::INVALID {
                ensure(op.oprresult == Oid::INVALID && op.oprcom == Oid::INVALID && op.oprcanmerge == 0 && op.oprcanhash == 0)?;
            } else {
                ensure(op.accepts(&self.require::<Proc>(op.oprcode)?))?;
            }
            ensure(op.oprcom == Oid::INVALID || (op.oprcom == op.oid && op.oprleft == op.oprright))?;
            if op.oprnegate != Oid::INVALID {
                let peer = self.require::<Operator>(op.oprnegate)?;
                ensure(peer.oid != op.oid && peer.oprnegate == op.oid
                    && peer.oprleft == op.oprleft && peer.oprright == op.oprright)?;
            }
            for target in op.references() {
                consume(op.address(), target, Normal)?;
            }
        }
        let mut defaults = BTreeSet::new();
        for family in self
            .all::<OperatorFamily>()?
            .into_iter()
            .filter(|f| f.oid >= first)
        {
            self.require::<Namespace>(family.opfnamespace)?;
            if family.opfmethod == crate::opclass::GIN {
                ensure(family.opfname == crate::opclass::TRIGRAM_NAME
                    && self.outgoing(Address::opfamily(family.oid))?.iter().any(|d| d.deptype == "e"))?;
            } else {
                IndexMethod::from_oid(family.opfmethod)?;
            }
            consume(
                Address::opfamily(family.oid),
                Address::namespace(family.opfnamespace),
                Normal,
            )?;
        }
        let mut operators = 0;
        let mut procedures = 0;
        for class in self
            .all::<OperatorClass>()?
            .into_iter()
            .filter(|p| p.oid >= first)
        {
            let family = self.require::<OperatorFamily>(class.opcfamily)?;
            self.require::<Namespace>(class.opcnamespace)?;
            ensure(
                class.opcmethod == family.opfmethod
                    && family.oid >= first
                    && (class.opcdefault == 0 || defaults.insert((class.opcmethod,class.opcintype)))
                    && (class.opckeytype == Oid::INVALID || class.is_trigram()),
            )?;
            let owner = Address::opclass(class.oid);
            consume(owner, Address::namespace(class.opcnamespace), Normal)?;
            consume(owner, Address::opfamily(family.oid), Auto)?;
            if class.opcintype >= first {
                self.require::<TypeDefinition>(class.opcintype)?;
                consume(owner, Address::row_type(class.opcintype), Normal)?;
            }
            if class.is_trigram() {
                ensure(self.outgoing(owner)?.iter().any(|d| d.deptype == "e"))?;
                continue;
            }
            let method = IndexMethod::from_oid(class.opcmethod)?;
            for strategy in 1..=method.strategies() as i64 {
                let member = class.operator(self, strategy)?;
                let op = self.require::<Operator>(member.amopopr)?;
                ensure(
                    member.amopmethod == class.opcmethod
                        && member.amoppurpose == OperatorPurpose::Search
                        && member.amopsortfamily == Oid::INVALID
                        && op.oprleft == class.opcintype
                        && op.oprright == class.opcintype
                        && op.oprresult == sql_types::postgres::Oid::BOOL,
                )?;
                consume(
                    Address::whole(AccessOperator::DEF.oid, member.oid),
                    owner,
                    Internal,
                )?;
                if op.oid >= first {
                    consume(Address::whole(AccessOperator::DEF.oid, member.oid), op.address(), Normal)?;
                }
                operators += 1;
            }
            let partition = class.support_member(self)?;
            ensure(partition.is_some() || method == IndexMethod::Hash)?;
            for support in partition.into_iter().chain(class.hash_member(self)?) {
                let function = self.require::<Proc>(support.amproc)?;
                if method == IndexMethod::Hash && support.amprocnum == 1 {
                    ensure(method.accepts_hash(class.opcintype, &function))?;
                } else {
                    ensure(class.opcintype.is_builtin() && method.accepts_support(class.opcintype, &function))?;
                }
                let member = Address::whole(AccessProcedure::DEF.oid, support.oid);
                consume(member, owner, Internal)?;
                consume(member, Address::procedure(support.amproc), Normal)?;
                procedures += 1;
            }
        }
        ensure(
            self.all::<AccessOperator>()?.iter().filter(|member| member.oid >= first).count() == operators
                && self.all::<AccessProcedure>()?.len() == procedures,
        )
    }
}
