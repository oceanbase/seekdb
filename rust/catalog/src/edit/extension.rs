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
use std::collections::BTreeSet;

pub struct NativeExtension {
    pub name: &'static str,
    pub version: &'static str,
    pub description: &'static str,
    members: Members,
}

enum Members {
    Functions(&'static [Oid]),
    Trigram,
}

pub const NATIVE_EXTENSIONS: &[NativeExtension] = &[
    NativeExtension {
        name: "pgcrypto",
        version: "native-uuid-1",
        description: "Native cryptographic UUID generation (gen_random_uuid)",
        members: Members::Functions(&[Oid(3432)]), // gen_random_uuid()
    },
    NativeExtension {
        name: "pg_trgm",
        version: "native-gin-2",
        description: "Native GIN trigram indexing and similarity(text, text) (gin_trgm_ops)",
        members: Members::Trigram,
    },
];

fn exported_function(oid: Oid) -> Result<(&'static str, FunctionDefinition), Error> {
    let proc = sql_types::postgres::routines::routine(oid).ok_or(Error::InvalidCatalog)?;
    if !proc.args.is_empty() || proc.kind != sql_types::postgres::routines::ProcedureKind::Function {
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
            args: vec![],
            names: vec![],
            outputs: Vec::new(),
            result,
            language: sql_types::postgres::routines::RoutineLanguage::Sql,
            internal: false,
            strict: false,
            notices: vec![],
            returns_set: false,
            volatility: proc.volatility,
            source: format!("SELECT pg_catalog.{}()", proc.name),
            body: query::FunctionBody::Expression(Box::new(body)),
        },
    ))
}

fn similarity_function() -> FunctionDefinition {
    let text = Oid::TEXT.sql_type();
    let result = Oid::FLOAT4.sql_type();
    let arg = |slot: u64| {
        query::Expr::Column(query::ColumnRef::Column(query::Var {
            relation: query::RelationIndex(0),
            identity: query::ColumnIdentity::Catalog(query::CatalogColumnId(slot)),
            column_type: sql_types::ColumnDesc::new(text.clone(), true),
            width: catalog_types::ColumnWidth::Default,
            generated: false,
        }))
    };
    let body = query::Expr::Call {
        sql: None,
        function: query::Function::TrigramSimilarity,
        operands: Box::new([arg(1), arg(2)]),
        nullable: true,
        return_type: result.clone(),
    };
    FunctionDefinition {
        security_definer: false,
        config: Vec::new(),
        assertions: Vec::new(),
        variadic: Oid::INVALID,
        leakproof: false,
        cost: 1.0,
        parallel: "s",
        kind: sql_types::postgres::routines::ProcedureKind::Function,
        defaults: vec![],
        replace: false,
        standard: false,
        atomic: false,
        args: vec![text.clone(), text],
        names: vec![String::new(), String::new()],
        outputs: Vec::new(),
        result,
        language: sql_types::postgres::routines::RoutineLanguage::Sql,
        internal: true,
        strict: true,
        notices: vec![],
        returns_set: false,
        volatility: sql_types::postgres::routines::Volatility::Immutable,
        source: "similarity".into(),
        body: query::FunctionBody::Expression(Box::new(body)),
    }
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
        let w = self.writer();
        let owner = ObjectAddress::whole(Extension::DEF.oid, oid);
        let functions = match module.members {
            Members::Trigram => {
                self.install_trigram(namespace, owner)?;
                let (member, _) = self.insert_function(
                    TableName { schema, table: "similarity" },
                    similarity_function(),
                )?;
                w.record_dependency(
                    ObjectAddress::procedure(member),
                    owner,
                    DependencyKind::Extension,
                )?;
                return Ok(true);
            }
            Members::Functions(functions) => functions,
        };
        for &function in functions {
            let (table, def) = exported_function(function)?;
            let (member, _) = self.insert_function(TableName { schema, table }, def)?;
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
            .lookup::<Extension>(Extension::NAME_INDEX, name.as_bytes())?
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
            let module = NATIVE_EXTENSIONS.iter().find(|m| m.name == row.extname);
            let legacy_trigram = row.extname == "pg_trgm" && row.extversion == "native-gin-1";
            if !legacy_trigram && module.is_some_and(|m| m.version != row.extversion) {
                return Err(Error::InvalidCatalog);
            }
            let members = module.map(|m| &m.members);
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
            let mut similarity = None;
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
                    (Some(Members::Trigram), ty) if ty == Proc::DEF.oid && !legacy_trigram && similarity.is_none() => {
                        let proc = self.require::<Proc>(id)?;
                        if !proc.user_defined() {
                            return Err(Error::InvalidCatalog);
                        }
                        similarity = Some(proc);
                    }
                    (Some(Members::Trigram), ty) if ty == OperatorClass::DEF.oid && class.is_none() => {
                        class = Some(self.require::<OperatorClass>(id)?);
                    }
                    (Some(Members::Trigram), ty) if ty == OperatorFamily::DEF.oid && family.is_none() => {
                        family = Some(self.require::<OperatorFamily>(id)?);
                    }
                    _ => return Err(Error::InvalidCatalog),
                }
            }
            match members {
                None => {}
                Some(Members::Functions(declared)) if functions == declared.len() => {}
                Some(Members::Trigram) => {
                    let class = class.ok_or(Error::InvalidCatalog)?;
                    let family = family.ok_or(Error::InvalidCatalog)?;
                    if !legacy_trigram {
                        let proc = similarity.ok_or(Error::InvalidCatalog)?;
                        // The extension dependency identifies the same member OID even when
                        // ALTER FUNCTION changes its name, owner or schema. Its internal
                        // routine identity and signature cannot be changed in place.
                        if proc.prolang != Oid(12)
                            || proc.prosrc != "similarity"
                            || proc.prokind != sql_types::postgres::routines::ProcedureKind::Function
                            || proc.prorettype != Oid::FLOAT4
                            || proc.proretset != 0
                            || proc.proargtypes != format!("{} {}", Oid::TEXT.0, Oid::TEXT.0)
                        {
                            return Err(Error::InvalidCatalog);
                        }
                    }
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
