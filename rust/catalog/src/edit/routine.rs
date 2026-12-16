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
use crate::DependencyEdge;
use catalog_storage::ObjectLockMode;
use sql_types::postgres::{routines::Volatility, TypeRef};

pub struct FunctionDefinition {
    pub args: Vec<TypeRef>,
    pub names: Vec<String>,
    pub result: sql_types::postgres::TypeRef,
    pub plpgsql: bool,
    pub strict: bool,
    pub notices: Vec<query::FunctionNotice>,
    pub returns_set: bool,
    pub volatility: Volatility,
    pub source: String,
    pub body: query::FunctionBody,
}

impl CatalogEdit<'_> {
    pub fn stage_function(
        &self,
        name: TableName<'_>,
        def: FunctionDefinition,
    ) -> Result<(), Error> {
        check_name(name.table)?;
        let w = self.writer();
        let ns = self.lock_namespace(w.read, name.schema, false)?;
        let signature = signature_vector(&def.args);
        let key = procedure_key(name.table, &signature, ns.oid);
        if w.read.lookup::<Proc>(Oid(2691), &key)?.is_some() {
            return Err(Error::FunctionExists(name.table.into()));
        }
        if (matches!(def.body, query::FunctionBody::Block(_)) &&
                (!def.plpgsql || def.returns_set || def.volatility != Volatility::Volatile || !def.notices.is_empty()))
            || def.args.len() != def.names.len()
            || def
                .body
                .logical_type()
                .is_none_or(|ty| ty.oid != def.result.oid)
        {
            return Err(Error::UnsupportedConstraint);
        }
        let (body, mut refs) = query::codec::encode_body(
            query::codec::RoutineBody { result: def.body, notices: def.notices },
            &def.args, &w.read.resolver(),
        ).map_err(|_| Error::UnsupportedConstraint)?;
        refs.row_types.extend(def.args.iter().chain([&def.result])
            .filter(|ty| ty.oid >= Oid(FIRST)).map(|ty| ty.oid));
        self.lock_references(&refs)?;
        let oid = w.oid()?;
        w.insert(&Proc {
            oid,
            proname: name.table.into(),
            pronamespace: ns.oid,
            proowner: Oid(10), proparallel: "u".into(), prosecdef: 0, proleakproof: 0, proacl: None,
            prolang: if def.plpgsql { Proc::PLPGSQL } else { Proc::SQL },
            prorettype: def.result.oid,
            pronargs: def.args.len().try_into()?,
            proargtypes: signature,
            proargnames: def
                .names
                .iter()
                .any(|s| !s.is_empty())
                .then(|| sql_types::postgres::encode_text_array(def.names)),
            proisstrict: def.strict.into(),
            proretset: def.returns_set.into(),
            provolatile: def.volatility.code().into(),
            prokind: "f".into(),
            prosrc: def.source,
            _body: body,
        })?;
        for dep in DependencyEdge::references(ObjectAddress::procedure(oid), &refs, None)? {
            w.record_dependency(dep.dependent, dep.referenced, dep.kind)?;
        }
        w.record_dependency(
            ObjectAddress::procedure(oid),
            ObjectAddress::namespace(ns.oid),
            DependencyKind::Normal,
        )
    }

    pub(super) fn lock_procedure(&self, oid: Oid, mode: ObjectLockMode) -> Result<(), Error> {
        let row = self.writer().read.get::<Proc>(oid)?.ok_or_else(|| {
            Error::Transaction(error::transaction::Failure::StaleSchema)
        })?;
        if !row.user_defined() {
            return Err(Error::WrongObjectType);
        }
        self.lock_record(&row, catalog_storage::ObjectLockKind::Procedure, mode)
    }

    pub fn set_function_strict(&self, oid: Oid, strict: bool) -> Result<(), Error> {
        self.lock_procedure(oid, ObjectLockMode::AccessExclusive)?;
        let w = self.writer();
        let old = w.read.require::<Proc>(oid)?;
        if old.proisstrict == i64::from(strict) {
            return Ok(());
        }
        let mut next = old.clone();
        next.proisstrict = strict.into();
        w.change(Some(&old), Some(&next))?;
        // Stored expressions retain the function OID. Descriptors may also
        // hold a compiled program containing the previous invocation policy.
        for dep in w.read.incoming(ObjectAddress::procedure(oid))? {
            let object = dep.edge()?.dependent;
            let id = object.object_id;
            let relation = match object.class_id {
                class if class == Constraint::DEF.oid => w.read.require::<Constraint>(id)?.conrelid,
                class if class == DefaultExpr::DEF.oid => w.read.require::<DefaultExpr>(id)?.adrelid,
                class if class == Rewrite::DEF.oid => w.read.require::<Rewrite>(id)?.ev_class,
                class if class == Class::DEF.oid => id,
                _ => continue,
            };
            w.invalidate_relation(relation)?;
        }
        Ok(())
    }

    pub fn function_for_drop(&self, oid: Oid) -> Result<ObjectAddress, Error> {
        self.lock_procedure(oid, ObjectLockMode::AccessExclusive)?;
        Ok(ObjectAddress::procedure(oid))
    }
}
