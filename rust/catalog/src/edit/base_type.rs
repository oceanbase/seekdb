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

//! Base types backed by an existing scalar codec. Verify both I/O
//! signatures before completing a shell or opening it after recovery.
use super::*;
use catalog_storage::ObjectLockMode;
use sql_types::postgres::routines::{ProcedureKind, Volatility};

impl TypeDefinition {
    pub fn is_base_definition(&self) -> bool {
        self.oid >= Oid(FIRST) && self.typtype == "b" && self.typelem == Oid::INVALID
    }
}

impl Proc {
    pub(crate) fn base_io(&self) -> Option<(Oid, Oid, bool)> {
        if self.pronargs != 1
            || self.proretset != 0
            || !self._body.is_empty()
        {
            return None;
        }
        let arg = Oid(self.proargtypes.parse().ok()?);
        if self.prolang == Proc::C && self.probin.as_ref().is_some_and(|s| !s.is_empty()) {
            let input = arg == Oid::CSTRING;
            let ty = if input { self.prorettype } else { arg };
            return (ty >= Oid(FIRST) && (input || self.prorettype == Oid::CSTRING))
                .then_some((ty, Oid::BYTEA, input));
        }
        if self.prolang != Oid(12) { return None; }
        let (storage, input) = match self.prosrc.as_str() {
            "textin" => (Oid::TEXT, true),
            "textout" => (Oid::TEXT, false),
            "int4in" => (Oid::INT4, true),
            "int4out" => (Oid::INT4, false),
            "int8in" => (Oid::INT8, true),
            "int8out" => (Oid::INT8, false),
            _ => return None,
        };
        let (defined, other) = if input {
            (self.prorettype, arg)
        } else {
            (arg, self.prorettype)
        };
        (other == Oid::CSTRING && defined >= Oid(FIRST)).then_some((defined, storage, input))
    }
}

pub(super) fn compatible_layout(a: Oid, b: Oid) -> bool {
    a == b || matches!((a, b),
        (Oid::INT4, Oid::FLOAT4) | (Oid::FLOAT4, Oid::INT4)
        | (Oid::INT8, Oid::FLOAT8) | (Oid::FLOAT8, Oid::INT8))
}

impl Reader<'_> {
    pub(crate) fn base_storage(self, ty: &TypeDefinition) -> Result<Oid, Error> {
        let input = self.require::<Proc>(ty.typinput)?.base_io();
        let output = self.require::<Proc>(ty.typoutput)?.base_io();
        if let Some((id, storage, true)) = input {
            if id == ty.oid && output == Some((id, storage, false)) {
                return Ok(storage);
            }
        }
        Err(Error::InvalidCatalog)
    }
}

impl CatalogEdit<'_> {
    pub fn create_shell(&self, name: TableName<'_>) -> Result<Oid, Error> {
        if !self.superuser()? {
            return Err(Error::PermissionDenied("create a base type"));
        }
        check_name(name.table)?;
        let w = self.writer();
        let ns = self.creation_namespace(w.read, name.schema)?;
        let id = w.oid()?;
        let mut ty = TypeDefinition::enumeration(id, name.table, ns.oid);
        ty.typowner = self.actor;
        ty.typtype = "b".into();
        ty.typcategory = "P".into();
        ty.typisdefined = 0;
        w.insert_type_pair(ty, super::type_name::TypeOrigin::Declared)?;
        w.record_dependency(
            ObjectAddress::row_type(id),
            ObjectAddress::namespace(ns.oid),
            DependencyKind::Normal,
        )?;
        Ok(id)
    }

    pub fn create_io_function(
        &self,
        name: TableName<'_>,
        arg: Oid,
        result: Oid,
        symbol: &str,
        library: Option<&str>,
    ) -> Result<(), Error> {
        if !self.superuser()? {
            return Err(Error::PermissionDenied("use language internal"));
        }
        check_name(name.table)?;
        let w = self.writer();
        let ns = self.creation_namespace(w.read, name.schema)?;
        let key = procedure_key(name.table, &arg.to_string(), ns.oid);
        if w.read.lookup::<Proc>(Oid(2691), &key)?.is_some() {
            return Err(Error::FunctionExists(name.table.into()));
        }
        let row = Proc {
            oid: w.oid()?,
            proname: name.table.into(),
            pronamespace: ns.oid,
            proowner: self.actor,
            prosupport: Oid::INVALID, proparallel: "u".into(),
            prosecdef: 0,
            proleakproof: 0,
            proacl: None,
            prolang: if library.is_some() { Proc::C } else { Oid(12) },
            prorettype: result,
            pronargs: 1,
            provariadic: Oid::INVALID,
            proargtypes: arg.to_string(),
            proallargtypes: None, proargmodes: None, proargnames: None,
            pronargdefaults: 0,
            proargdefaults: None,
            prosqlbody: None,
            proconfig: None,
            proisstrict: 1,
            proretset: 0,
            provolatile: Volatility::Immutable,
            prokind: ProcedureKind::Function,
            prosrc: symbol.into(),
            probin: library.map(str::to_owned),
            _body: Vec::new(),
        };
        let (ty, _, _) = row.base_io().ok_or(Error::UnsupportedConstraint)?;
        let target = self.bound_type(ty)?;
        if !target.is_base_definition() {
            return Err(Error::WrongObjectType);
        }
        self.lock_scalar_type(&target, ObjectLockMode::AccessShare)?;
        w.insert_with_defaults(&row, ns.oid)?;
        for reference in [
            ObjectAddress::namespace(ns.oid),
            ObjectAddress::row_type(ty),
        ] {
            w.record_dependency(
                ObjectAddress::procedure(row.oid),
                reference,
                DependencyKind::Normal,
            )?;
        }
        Ok(())
    }

    pub fn complete_base_type(
        &self,
        oid: Oid,
        input: Oid,
        output: Oid,
        layout: crate::BaseLayout,
    ) -> Result<(), Error> {
        if !self.superuser()? {
            return Err(Error::PermissionDenied("create a base type"));
        }
        let old = self.owned_scalar_type(oid, false)?;
        if !old.is_base_definition() || old.typisdefined != 0 {
            return Err(Error::TypeExists(old.typname));
        }
        for proc in [input, output] {
            self.lock_procedure(proc, ObjectLockMode::AccessShare)?;
        }
        let w = self.writer();
        let mut next = old.clone();
        next.typinput = input;
        next.typoutput = output;
        // LIKE copies the physical layout. The input and output routines
        // still determine the representation exposed to the executor.
        let io = w.read.base_storage(&next)?;
        next.typcategory = "U".into();
        match layout {
            crate::BaseLayout::Like { storage, collatable, category } => {
                if !category.is_ascii_graphic() { return Err(Error::UnsupportedConstraint); }
                next.typcategory = char::from(category).to_string();
                if io == Oid::BYTEA || !compatible_layout(io, storage) || (collatable && storage != Oid::TEXT) {
                    return Err(Error::UnsupportedConstraint);
                }
                let base = self.bound_type(storage)?;
                next.typlen = base.typlen;
                next.typalign = base.typalign;
                if collatable { next.typcollation = base.typcollation; }
            }
            crate::BaseLayout::Fixed { size, alignment, modifiers } => {
                if io != Oid::BYTEA || size <= 0 { return Err(Error::UnsupportedConstraint); }
                next.typlen = size.into();
                next.typalign = alignment.to_string();
                if let Some((input, output)) = modifiers {
                    next.typmodin = input;
                    next.typmodout = output;
                }
            }
        }
        next.typisdefined = 1;
        w.change(Some(&old), Some(&next))?;
        let array = self.bound_type(old.typarray)?;
        w.change(Some(&array), Some(&next.array_row(array.typname.clone())))?;
        for proc in [input, output] {
            w.record_dependency(
                ObjectAddress::row_type(oid),
                ObjectAddress::procedure(proc),
                DependencyKind::Normal,
            )?;
        }
        Ok(())
    }
}
