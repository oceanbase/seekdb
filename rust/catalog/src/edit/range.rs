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

//! A declared range owns a multirange. Each owns its own array. Only the
//! declared type receives default privileges and a shared owner dependency.
use super::type_name::TypeOrigin;
use super::*;
use catalog_storage::ObjectLockMode::AccessShare;

pub struct RangeSpec<'a> {
    pub subtype: Oid,
    pub subdiff: Oid,
    pub opclass: Oid,
    pub collation: Oid,
    pub multirange: Option<TableName<'a>>,
}

impl TypeDefinition {
    pub(crate) fn range(oid: Oid, name: &str, namespace: Oid, owner: Oid, multi: bool) -> Self {
        Self {
            oid,
            typname: name.into(),
            typnamespace: namespace,
            typowner: owner,
            typtype: if multi { "m" } else { "r" }.into(),
            typcategory: "R".into(),
            typlen: -1,
            typtypmod: -1,
            typisdefined: 1, typinput: Oid::INVALID, typoutput: Oid::INVALID,
            typmodin: Oid::INVALID, typmodout: Oid::INVALID,
            typstorage: "x".into(),
            typalign: "i".into(),
            typdelim: ",".into(),
            typispreferred: 0,
            typnotnull: 0,
            typrelid: Oid::INVALID,
            typelem: Oid::INVALID,
            typarray: Oid::INVALID,
            typcollation: Oid::INVALID,
            typbasetype: Oid::INVALID,
            typdefault: None, typdefaultbin: None,
            typacl: None,
        }
    }
}

fn multirange_name(name: &str) -> String {
    if name.contains("range") {
        let mut result = name.replacen("range", "multirange", 1);
        result.truncate(result.floor_char_boundary(63));
        result
    } else {
        format!("{}_multirange", &name[..name.floor_char_boundary(52)])
    }
}

impl CatalogEdit<'_> {
    pub fn stage_range(&self, name: TableName<'_>, spec: RangeSpec<'_>) -> Result<(), Error> {
        check_name(name.table)?;
        let w = self.writer();
        let ns = self.creation_namespace(w.read, name.schema)?.oid;
        let (multi, multi_ns) = match spec.multirange {
            Some(explicit) => {
                let target = if explicit.schema.is_empty() || explicit.schema == name.schema {
                    ns
                } else {
                    self.creation_namespace(w.read, explicit.schema)?.oid
                };
                (explicit.table.to_owned(), target)
            }
            None => (multirange_name(name.table), ns),
        };
        check_name(&multi)?;
        if multi_ns == ns && multi == name.table {
            return Err(Error::ConflictingTypeName(multi, ns));
        }

        let base = self.bound_type(spec.subtype)?;
        if spec.subtype >= Oid(crate::FIRST) {
            self.lock_column_types(None, [spec.subtype].into_iter().collect())?;
        }
        if spec.opclass >= Oid(crate::FIRST) {
            self.lock_operator_class(spec.opclass, AccessShare)?;
        }
        if spec.subdiff >= Oid(crate::FIRST) {
            self.lock_procedure(spec.subdiff, AccessShare)?;
        }
        let class = w.read.require::<OperatorClass>(spec.opclass)?;
        let input = if base.typtype == "d" {
            w.read.resolver().domain_type(base.oid)?.ok_or(Error::InvalidCatalog)?.base_type().oid()
        } else if base.typtype == "c" {
            Oid::RECORD
        } else {
            base.oid
        };
        if class.opcmethod != crate::opclass::BTREE
            || !class.accepts(input)
            || (base.typcollation == Oid::INVALID) != (spec.collation == Oid::INVALID)
        {
            return Err(Error::WrongObjectType);
        }
        if spec.collation != Oid::INVALID {
            w.read.require::<Collation>(spec.collation)?;
        }

        let id = w.oid()?;
        let companion = w.oid()?;
        w.insert_type_pair(
            TypeDefinition::range(id, name.table, ns, self.actor, false),
            TypeOrigin::Declared,
        )?;
        // An explicit multirange name can displace an existing array but
        // cannot reuse the array name allocated by this same statement.
        let snapshot = w.tx.view()?;
        let current = Writer {
            read: Reader {
                snapshot: snapshot.as_ref(),
                ..w.read
            },
            ..w
        };
        if let Some(existing) = current
            .read
            .lookup::<TypeDefinition>(Oid(2704), &qualified(&multi, multi_ns))?
        {
            if existing.typelem == id {
                return Err(Error::ConflictingTypeName(multi, multi_ns));
            }
            if spec.multirange.is_none() {
                return Err(Error::MultirangeNameExists(multi, name.table.into()));
            }
        }
        current.insert_type_pair(
            TypeDefinition::range(companion, &multi, multi_ns, self.actor, true),
            TypeOrigin::Internal,
        )?;

        // No constructor or canonicalization routine is installed by this
        // DDL path. Never expose an OID without a corresponding pg_proc row.
        w.insert(&RangeDefinition {
            rngtypid: id,
            rngsubtype: spec.subtype,
            rngmultitypid: companion,
            rngcollation: spec.collation,
            rngsubopc: spec.opclass,
            rngconstruct2: Oid::INVALID,
            rngconstruct3: Oid::INVALID,
            rngmltconstruct0: Oid::INVALID,
            rngmltconstruct1: Oid::INVALID,
            rngmltconstruct2: Oid::INVALID,
            rngcanonical: Oid::INVALID,
            rngsubdiff: spec.subdiff,
        })?;
        let range = ObjectAddress::row_type(id);
        let multirange = ObjectAddress::row_type(companion);
        for (object, ns) in [(range, ns), (multirange, multi_ns)] {
            w.record_dependency(object, ObjectAddress::namespace(ns), DependencyKind::Normal)?;
        }
        if spec.subtype >= Oid(crate::FIRST) {
            w.record_dependency(
                range,
                ObjectAddress::row_type(spec.subtype),
                DependencyKind::Normal,
            )?;
        }
        if spec.opclass >= Oid(crate::FIRST) {
            w.record_dependency(
                range,
                ObjectAddress::opclass(spec.opclass),
                DependencyKind::Normal,
            )?;
        }
        if spec.subdiff >= Oid(crate::FIRST) {
            w.record_dependency(
                range,
                ObjectAddress::procedure(spec.subdiff),
                DependencyKind::Normal,
            )?;
        }
        w.record_dependency(multirange, range, DependencyKind::Internal)
    }
}
