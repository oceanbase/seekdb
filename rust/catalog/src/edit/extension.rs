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

//! A database-local extension and its functions form one dependency group.
use super::*;
use crate::DependencyEdge;
use catalog_storage::{ObjectLockKind, ObjectLockMode};
use std::collections::BTreeSet;

pub struct NativeExtension {
    pub name: &'static str,
    pub version: &'static str,
    pub description: &'static str,
    functions: &'static [Oid],
}

pub const NATIVE_EXTENSIONS: &[NativeExtension] = &[NativeExtension {
    name: "pgcrypto",
    version: "native-uuid-1",
    description: "Native cryptographic UUID generation (gen_random_uuid)",
    functions: &[Oid(3432)], // gen_random_uuid()
}];

fn exported_function(oid: Oid) -> Result<(&'static str, FunctionDefinition), Error> {
    let proc = sql_types::postgres::routines::routine(oid).ok_or(Error::InvalidCatalog)?;
    if !proc.args.is_empty() || proc.implementation.is_aggregate() {
        return Err(Error::InvalidCatalog);
    }
    let result = proc.result.sql_type();
    let body = query::Expr::Call {
        sql: None,
        function: proc.into(),
        operands: Box::default(),
        nullable: false,
        return_type: result.clone(),
    };
    Ok((
        proc.name,
        FunctionDefinition {
            defaults: vec![],
            replace: false,
            args: vec![],
            names: vec![],
            result,
            plpgsql: false,
            strict: false,
            notices: vec![],
            returns_set: false,
            volatility: proc.implementation.volatility(),
            source: format!("SELECT pg_catalog.{}()", proc.name),
            body: query::FunctionBody::Expression(Box::new(body)),
        },
    ))
}

impl CatalogEdit<'_> {
    pub fn install_extension(&self, module: &NativeExtension, schema: &str) -> Result<bool, Error> {
        let name = module.name;
        let w = self.writer();
        if w.read
            .lookup::<Extension>(Oid(3081), name.as_bytes())?
            .is_some()
        {
            return Ok(false);
        }
        if !self.superuser()? {
            return Err(Error::PermissionDenied("create extension"));
        }
        let functions = module.functions;
        if functions.is_empty() {
            return Err(Error::UnsupportedConstraint);
        }
        let ns = self.lock_namespace(w.read, schema, false)?;
        let oid = w.oid()?;
        w.insert(&Extension {
            oid,
            extname: name.into(),
            extowner: self.actor,
            extnamespace: ns.oid,
            extrelocatable: 1,
            extversion: module.version.into(),
        })?;
        let owner = ObjectAddress::whole(Extension::DEF.oid, oid);
        w.record_dependency(
            owner,
            ObjectAddress::namespace(ns.oid),
            DependencyKind::Normal,
        )?;
        for &function in functions {
            let (table, def) = exported_function(function)?;
            let member = self.insert_function(TableName { schema, table }, def)?;
            w.record_dependency(
                ObjectAddress::procedure(member),
                owner,
                DependencyKind::Extension,
            )?;
        }
        Ok(true)
    }

    pub(super) fn lock_extension(&self, row: &Extension) -> Result<(), Error> {
        self.lock_record(
            row,
            ObjectLockKind::SchemaMember,
            ObjectLockMode::AccessExclusive,
        )
    }

    pub fn extension_for_drop(&self, name: &str) -> Result<Option<ObjectAddress>, Error> {
        let Some(row) = self
            .writer()
            .read
            .lookup::<Extension>(Oid(3081), name.as_bytes())?
        else {
            return Ok(None);
        };
        if self.actor != row.extowner && !self.superuser()? {
            return Err(Error::NotOwner("extension", name.into()));
        }
        self.lock_extension(&row)?;
        Ok(Some(ObjectAddress::whole(Extension::DEF.oid, row.oid)))
    }
}

impl Reader<'_> {
    pub(crate) fn verify_extensions(
        self,
        edges: &mut BTreeSet<DependencyEdge>,
    ) -> Result<(), Error> {
        let mut seen_members = BTreeSet::new();
        for row in self.all::<Extension>()? {
            let module = NATIVE_EXTENSIONS
                .iter()
                .find(|m| m.name == row.extname && m.version == row.extversion)
                .ok_or(Error::InvalidCatalog)?;
            self.require::<Role>(row.extowner)?;
            self.require::<Namespace>(row.extnamespace)?;
            let group = ObjectAddress::whole(Extension::DEF.oid, row.oid);
            if !edges.remove(&DependencyEdge {
                dependent: group,
                referenced: ObjectAddress::namespace(row.extnamespace),
                kind: DependencyKind::Normal,
            }) {
                return Err(Error::InvalidCatalog);
            }
            let mut members = 0;
            for dep in self.incoming(group)? {
                let edge = dep.edge()?;
                if edge.kind != DependencyKind::Extension
                    || edge.dependent.class_id != Proc::DEF.oid
                    || !seen_members.insert(edge.dependent)
                    || !edges.remove(&edge)
                {
                    return Err(Error::InvalidCatalog);
                }
                let proc = self.require::<Proc>(edge.dependent.object_id)?;
                if !proc.user_defined() {
                    return Err(Error::InvalidCatalog);
                }
                members += 1;
            }
            if members != module.functions.len() {
                return Err(Error::InvalidCatalog);
            }
        }
        Ok(())
    }
}
