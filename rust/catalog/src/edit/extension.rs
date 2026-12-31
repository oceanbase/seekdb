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

//! A database-local extension and its members form one dependency group.
use super::*;
use crate::DependencyEdge;
use catalog_storage::{ObjectLockKind, ObjectLockMode};
use sql_types::postgres::builtins::procedure::{GEN_RANDOM_UUID, PG_TRGM_SIMILARITY};
use std::collections::BTreeSet;

pub struct NativeExtension {
    pub name: &'static str,
    pub version: &'static str,
    pub description: &'static str,
    members: Members,
}

#[derive(Clone, Copy)]
enum Members {
    Functions(&'static [(&'static str, Oid)]),
    Trigram(&'static [(&'static str, Oid)]),
}

impl Members {
    fn functions(self) -> &'static [(&'static str, Oid)] {
        match self {
            Self::Functions(functions) | Self::Trigram(functions) => functions,
        }
    }
}

// The dependency identifies the member even after RENAME or SET SCHEMA.
// Check only the signature, not attributes that ALTER FUNCTION can change.
fn matches_signature(proc: &Proc, kernel: Oid) -> bool {
    sql_types::postgres::routines::routine(kernel).is_some_and(|expected| {
        proc.prokind == expected.kind
            && proc.proargtypes == argument_vector(expected.args)
            && proc.pronargs == expected.args.len() as i64
            && proc.provariadic == expected.variadic
            && proc.prorettype == expected.result
            && proc.proretset == i64::from(expected.returns_set())
    })
}

pub const NATIVE_EXTENSIONS: &[NativeExtension] = &[
    NativeExtension {
        name: "pgcrypto",
        version: "native-uuid-1",
        description: "Native cryptographic UUID generation (gen_random_uuid)",
        members: Members::Functions(&[("gen_random_uuid", GEN_RANDOM_UUID)]),
    },
    NativeExtension {
        name: "pg_trgm",
        version: "native-gin-2",
        description: "Native trigram similarity and GIN indexing for LIKE and ILIKE (gin_trgm_ops)",
        members: Members::Trigram(&[("similarity", PG_TRGM_SIMILARITY)]),
    },
];

impl NativeExtension {
    // Each installed version has an exact membership contract, including on restart.
    fn members_at(&self, version: &str) -> Result<Members, Error> {
        match (self.name, version) {
            (_, v) if v == self.version => Ok(self.members),
            ("pg_trgm", "native-gin-1") => Ok(Members::Trigram(&[])),
            _ => Err(Error::InvalidCatalog),
        }
    }
}

fn exported_function(oid: Oid) -> Result<FunctionDefinition, Error> {
    let proc = sql_types::postgres::routines::routine(oid).ok_or(Error::InvalidCatalog)?;
    if proc.kind != sql_types::postgres::routines::ProcedureKind::Function {
        return Err(Error::InvalidCatalog);
    }
    let result = proc.result.sql_type();
    let args: Vec<_> = proc.args.iter().map(|oid| oid.sql_type()).collect();
    let parameters = (1..=args.len()).map(|index| format!("${index}")).collect::<Vec<_>>();
    let body = query::Expr::Call {
        sql: None,
        function: proc.into(),
        operands: args.iter().enumerate().map(|(index, ty)| {
            query::Expr::Column(query::ColumnRef::Column(query::Var {
                relation: query::RelationIndex(0),
                identity: query::ColumnIdentity::Catalog(query::CatalogColumnId(index as u64 + 1)),
                column_type: sql_types::ColumnDesc::new(ty.clone(), true),
                width: catalog_types::ColumnWidth::Default,
                generated: false,
            }))
        }).collect(),
        nullable: !args.is_empty(),
        return_type: result.clone(),
    };
    Ok(FunctionDefinition {
        security_definer: false,
        config: Vec::new(),
        assertions: Vec::new(),
        variadic: Oid::INVALID,
        leakproof: false, cost: 100.0, parallel: "u",
        kind: sql_types::postgres::routines::ProcedureKind::Function,
        defaults: vec![],
        replace: false,
        standard: false,
        atomic: false,
        names: vec![String::new(); args.len()],
        args,
        outputs: Vec::new(),
        result,
        language: sql_types::postgres::routines::RoutineLanguage::Sql,
        internal: false,
        strict: !proc.args.is_empty() && proc.null_behavior.is_strict(),
        notices: vec![],
        returns_set: false,
        volatility: proc.volatility,
        source: format!("SELECT pg_catalog.{}({})", proc.name, parameters.join(", ")),
        body: query::FunctionBody::Expression(Box::new(body)),
    })
}

impl CatalogEdit<'_> {
    pub fn register_extension(
        &self, name: &str, schema: &str, version: &str, relocatable: bool,
    ) -> Result<Option<(Oid, Oid)>, Error> {
        check_name(name)?;
        let w = self.writer();
        if w.read
            .lookup::<Extension>(Extension::NAME_INDEX, name.as_bytes())?
            .is_some()
        {
            return Ok(None);
        }
        if !self.superuser()? {
            return Err(Error::PermissionDenied("create extension"));
        }
        let ns = self.lock_namespace(w.read, schema, false)?;
        let oid = w.oid()?;
        w.change_owned(None, Some(&Extension {
            oid,
            extname: name.into(),
            extowner: self.actor,
            extnamespace: ns.oid,
            extrelocatable: relocatable.into(),
            extconfig: None, extcondition: None,
            extversion: version.into(),
        }))?;
        let owner = ObjectAddress::whole(Extension::DEF.oid, oid);
        w.record_dependency(
            owner,
            ObjectAddress::namespace(ns.oid),
            DependencyKind::Normal,
        )?;
        Ok(Some((oid, ns.oid)))
    }

    pub fn install_extension(&self, module: &NativeExtension, schema: &str) -> Result<bool, Error> {
        let Some((oid, namespace)) = self.register_extension(module.name, schema, module.version, true)? else {
            return Ok(false);
        };
        if let Members::Trigram(_) = module.members {
            self.install_trigram(namespace, ObjectAddress::whole(Extension::DEF.oid, oid))?;
        }
        self.install_functions(module, oid, schema)?;
        Ok(true)
    }

    fn install_functions(&self, module: &NativeExtension, oid: Oid, schema: &str) -> Result<(), Error> {
        for &(table, function) in module.members.functions() {
            self.stage_function(TableName { schema, table }, exported_function(function)?, Some(oid))?;
        }
        Ok(())
    }

    pub fn update_extension(&self, module: &NativeExtension) -> Result<bool, Error> {
        let Some(row) = self.locked_extension(module.name)? else { return Ok(false) };
        if row.extversion != module.version {
            // The only upgrade adds functions to the original GIN-only installation.
            module.members_at(&row.extversion)?;
            let w = self.writer();
            let ns = w.read.require::<Namespace>(row.extnamespace)?;
            self.install_functions(module, row.oid, &ns.nspname)?;
            let updated = Extension { extversion: module.version.into(), ..row.clone() };
            w.change_owned(Some(&row), Some(&updated))?;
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
        Ok(self.locked_extension(name)?.map(|row| ObjectAddress::whole(Extension::DEF.oid, row.oid)))
    }

    fn locked_extension(&self, name: &str) -> Result<Option<Extension>, Error> {
        let Some(row) = self
            .writer()
            .read
            .lookup::<Extension>(Extension::NAME_INDEX, name.as_bytes())?
        else {
            return Ok(None);
        };
        if self.actor != row.extowner && !self.superuser()? {
            return Err(Error::NotOwner("extension", name.into()));
        }
        self.lock_extension(&row)?;
        Ok(Some(row))
    }
}

impl Reader<'_> {
    pub(crate) fn verify_extensions(
        self,
        edges: &mut BTreeSet<DependencyEdge>,
    ) -> Result<(), Error> {
        let mut seen_members = BTreeSet::new();
        for row in self.all::<Extension>()? {
            let module = NATIVE_EXTENSIONS.iter().find(|m| m.name == row.extname);
            let members = module.map(|m| m.members_at(&row.extversion)).transpose()?;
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
            let mut pending = members.map(|m| m.functions().to_vec());
            let mut class = None;
            let mut family = None;
            for dep in self.incoming(group)? {
                let edge = dep.edge()?;
                if edge.kind != DependencyKind::Extension
                    || !seen_members.insert(edge.dependent)
                    || !edges.remove(&edge)
                {
                    return Err(Error::InvalidCatalog);
                }
                let id = edge.dependent.object_id;
                match (members, edge.dependent.class_id) {
                    (_, ty) if ty == Proc::DEF.oid => {
                        let proc = self.require::<Proc>(id)?;
                        if !proc.user_defined() {
                            return Err(Error::InvalidCatalog);
                        }
                        if let Some(functions) = &mut pending {
                            let pos = functions.iter().position(|&(_, oid)| matches_signature(&proc, oid))
                                .ok_or(Error::InvalidCatalog)?;
                            functions.swap_remove(pos);
                        }
                    }
                    (Some(Members::Trigram(_)), ty) if ty == OperatorClass::DEF.oid && class.is_none() => {
                        class = Some(self.require::<OperatorClass>(id)?);
                    }
                    (Some(Members::Trigram(_)), ty) if ty == OperatorFamily::DEF.oid && family.is_none() => {
                        family = Some(self.require::<OperatorFamily>(id)?);
                    }
                    _ => return Err(Error::InvalidCatalog),
                }
            }
            if pending.is_some_and(|functions| !functions.is_empty()) {
                return Err(Error::InvalidCatalog);
            }
            if let Some(Members::Trigram(_)) = members {
                let class = class.ok_or(Error::InvalidCatalog)?;
                let family = family.ok_or(Error::InvalidCatalog)?;
                if !class.is_trigram()
                    || family.oid != class.opcfamily
                    || family.opfname != class.opcname
                    || family.opfnamespace != row.extnamespace
                    || class.opcnamespace != row.extnamespace
                    || class.opcowner != row.extowner
                    || family.opfowner != row.extowner
                {
                    return Err(Error::InvalidCatalog);
                }
            }
        }
        Ok(())
    }
}
