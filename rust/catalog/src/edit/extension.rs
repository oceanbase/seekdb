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
use sql_types::postgres::{builtins::procedure, routines::{ProcedureKind, ResultNullability}};
use std::collections::BTreeSet;

pub struct NativeExtension {
    pub name: &'static str,
    /// The default version, which is the last entry of `versions`.
    pub version: &'static str,
    pub description: &'static str,
    /// Ordered oldest first. Each version keeps every function of the one before it.
    versions: &'static [(&'static str, Members)],
}

enum Members {
    Functions(&'static [Oid]),
    Trigram(&'static [Oid]),
}

pub enum ExtensionUpdate {
    Updated,
    Current(String),
    NoPath(String),
    Missing,
}

pub const NATIVE_EXTENSIONS: &[NativeExtension] = &[
    NativeExtension {
        name: "pgcrypto",
        version: "native-uuid-1",
        description: "Native cryptographic UUID generation (gen_random_uuid)",
        versions: &[("native-uuid-1", Members::Functions(&[Oid(3432)]))], // gen_random_uuid()
    },
    NativeExtension {
        name: "pg_trgm",
        version: "native-gin-2",
        description: "Native GIN trigram indexing for LIKE and ILIKE (gin_trgm_ops) and similarity",
        versions: &[
            ("native-gin-1", Members::Trigram(&[])),
            ("native-gin-2", Members::Trigram(&[procedure::SIMILARITY])),
        ],
    },
];

impl NativeExtension {
    fn position(&self, version: &str) -> Option<usize> {
        self.versions.iter().position(|(name, _)| *name == version)
    }

    fn members(&self, version: &str) -> Option<&Members> {
        self.position(version).map(|index| &self.versions[index].1)
    }

    pub fn has_version(&self, version: &str) -> bool {
        self.position(version).is_some()
    }

    /// Functions to add when updating between two versions, or `None` without a forward path.
    fn update_path(&self, from: &str, to: &str) -> Option<Vec<Oid>> {
        let (from, to) = (self.position(from)?, self.position(to)?);
        let ((Members::Functions(before), Members::Functions(after))
        | (Members::Trigram(before), Members::Trigram(after))) = (&self.versions[from].1, &self.versions[to].1)
        else {
            return None;
        };
        (from < to && before.iter().all(|oid| after.contains(oid)))
            .then(|| after.iter().copied().filter(|oid| !before.contains(oid)).collect())
    }
}

fn exported_function(oid: Oid) -> Result<(&'static str, FunctionDefinition), Error> {
    let signature = procedure::signature(oid).ok_or(Error::InvalidCatalog)?;
    let proc = signature.routine().ok_or(Error::InvalidCatalog)?;
    if !proc.executable || proc.kind != ProcedureKind::Function || proc.returns_set()
        || proc.variadic != Oid::INVALID
    {
        return Err(Error::InvalidCatalog);
    }
    let internal = signature.extension_only;
    let args: Vec<_> = proc.args.iter().map(|ty| ty.sql_type()).collect();
    let result = proc.result.sql_type();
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
        nullable: match proc.nullability {
            ResultNullability::Never => false,
            ResultNullability::Propagate => !args.is_empty(),
            ResultNullability::Always => true,
        },
        return_type: result.clone(),
    };
    Ok((
        proc.name,
        FunctionDefinition {
            security_definer: false,
            config: Vec::new(),
            assertions: Vec::new(),
            variadic: Oid::INVALID,
            leakproof: false,
            cost: if internal { 1.0 } else { 100.0 },
            parallel: if internal { "s" } else { "u" },
            kind: proc.kind,
            defaults: vec![],
            replace: false,
            standard: false,
            atomic: false,
            names: vec![String::new(); args.len()],
            args,
            outputs: Vec::new(),
            result,
            language: sql_types::postgres::routines::RoutineLanguage::Sql,
            internal,
            strict: internal && proc.null_behavior.is_strict(),
            notices: vec![],
            returns_set: false,
            volatility: proc.volatility,
            source: if internal { proc.name.into() } else { format!("SELECT pg_catalog.{}()", proc.name) },
            body: query::FunctionBody::Expression(Box::new(body)),
        },
    ))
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

    pub fn install_extension(&self, module: &NativeExtension, schema: &str, version: &str) -> Result<bool, Error> {
        let members = module.members(version).ok_or(Error::InvalidCatalog)?;
        let Some((oid, namespace)) = self.register_extension(module.name, schema, version, true)? else {
            return Ok(false);
        };
        let owner = ObjectAddress::whole(Extension::DEF.oid, oid);
        let functions = match *members {
            Members::Trigram(functions) => {
                self.install_trigram(namespace, owner)?;
                functions
            }
            Members::Functions(functions) => functions,
        };
        self.install_extension_functions(schema, owner, functions)?;
        Ok(true)
    }

    fn install_extension_functions(&self, schema: &str, owner: ObjectAddress, functions: &[Oid]) -> Result<(), Error> {
        let w = self.writer();
        for &function in functions {
            let (table, def) = exported_function(function)?;
            let (member, _) = self.insert_function(TableName { schema, table }, def)?;
            w.record_dependency(
                ObjectAddress::procedure(member),
                owner,
                DependencyKind::Extension,
            )?;
        }
        Ok(())
    }

    /// Adds the members a native version introduces in the extension's schema.
    /// Existing members, including operator classes and the indexes using them, stay in place.
    pub fn update_extension(&self, name: &str, target: Option<&str>) -> Result<ExtensionUpdate, Error> {
        let Some(old) = self.owned_extension(name)? else {
            return Ok(ExtensionUpdate::Missing);
        };
        let Some(target) = target else {
            return Ok(ExtensionUpdate::NoPath(old.extversion));
        };
        if old.extversion == target {
            return Ok(ExtensionUpdate::Current(old.extversion));
        }
        let Some(functions) = NATIVE_EXTENSIONS
            .iter()
            .find(|m| m.name == old.extname)
            .and_then(|m| m.update_path(&old.extversion, target))
        else {
            return Ok(ExtensionUpdate::NoPath(old.extversion));
        };
        let w = self.writer();
        let schema = w.read.require::<Namespace>(old.extnamespace)?.nspname;
        self.install_extension_functions(&schema, ObjectAddress::whole(Extension::DEF.oid, old.oid), &functions)?;
        w.change_owned(Some(&old), Some(&Extension { extversion: target.into(), ..old.clone() }))?;
        Ok(ExtensionUpdate::Updated)
    }

    pub(super) fn lock_extension(&self, row: &Extension) -> Result<(), Error> {
        self.lock_record(
            row,
            ObjectLockKind::SchemaMember,
            ObjectLockMode::AccessExclusive,
        )
    }

    fn owned_extension(&self, name: &str) -> Result<Option<Extension>, Error> {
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

    pub fn extension_for_drop(&self, name: &str) -> Result<Option<ObjectAddress>, Error> {
        Ok(self.owned_extension(name)?.map(|row| ObjectAddress::whole(Extension::DEF.oid, row.oid)))
    }
}

impl Reader<'_> {
    fn extension_implementation(self, proc: &Proc) -> Result<Oid, Error> {
        if proc.prolang != Oid(12) || proc.prokind != ProcedureKind::Function
            || proc.proretset != 0 || proc.provariadic != Oid::INVALID
        {
            return Err(Error::InvalidCatalog);
        }
        let function = self.resolver().function_program(proc)?.0;
        let query::FunctionBody::Expression(body) = &function.body else {
            return Err(Error::InvalidCatalog);
        };
        let query::Expr::Call { function: query::Function::Procedure(p), .. } = body.as_ref() else {
            return Err(Error::InvalidCatalog);
        };
        let signature = procedure::signature(p.oid).ok_or(Error::InvalidCatalog)?;
        if !signature.extension_only || proc.prosrc != signature.name() {
            return Err(Error::InvalidCatalog);
        }
        Ok(p.oid)
    }

    pub(crate) fn verify_extensions(
        self,
        edges: &mut BTreeSet<DependencyEdge>,
    ) -> Result<(), Error> {
        let mut seen_members = BTreeSet::new();
        for row in self.all::<Extension>()? {
            let members = match NATIVE_EXTENSIONS.iter().find(|m| m.name == row.extname) {
                Some(module) => Some(module.members(&row.extversion).ok_or(Error::InvalidCatalog)?),
                None => None,
            };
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
            let mut functions = 0;
            let mut implementations = BTreeSet::new();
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
                    (None | Some(Members::Functions(_)), ty) if ty == Proc::DEF.oid => {
                        if !self.require::<Proc>(id)?.user_defined() {
                            return Err(Error::InvalidCatalog);
                        }
                        functions += 1;
                    }
                    (Some(Members::Trigram(declared)), ty) if ty == Proc::DEF.oid => {
                        let implementation = self.extension_implementation(&self.require::<Proc>(id)?)?;
                        if !declared.contains(&implementation) || !implementations.insert(implementation) {
                            return Err(Error::InvalidCatalog);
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
            match members {
                None => {}
                Some(Members::Functions(declared)) if functions == declared.len() => {}
                Some(Members::Trigram(declared)) if implementations.len() == declared.len() => {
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
                _ => return Err(Error::InvalidCatalog),
            }
        }
        Ok(())
    }
}
