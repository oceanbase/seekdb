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

//! A language package owns the language and three non-SQL-callable Wasm
//! exports. Bootstrap and explicit installation publish the same objects.
use super::*;
use sql_types::postgres::routines::{ProcedureKind, Volatility};

pub struct LanguagePackage {
    pub name: String,
    pub version: String,
    pub digest: [u8; 32],
}
const ENTRIES: [(&str, &str, &str, Oid); 3] = [
    ("call_handler", "call-handler", "", Oid::LANGUAGE_HANDLER),
    ("inline_handler", "inline-handler", "2281", Oid::VOID),
    ("validator", "validator", "26", Oid::VOID),
];

impl CatalogEdit<'_> {
    pub fn install_language(&self, package: &LanguagePackage) -> Result<bool, Error> {
        if !self.superuser()? {
            return Err(Error::PermissionDenied("create language"));
        }
        let w = self.writer();
        if w.read
            .lookup::<Extension>(Extension::NAME_INDEX, package.name.as_bytes())?
            .is_some()
        {
            return Ok(false);
        }
        w.install_language(package)?;
        Ok(true)
    }
}

impl Writer<'_> {
    pub(crate) fn install_language(self, package: &LanguagePackage) -> Result<(), Error> {
        let name = &package.name;
        check_name(name)?;
        let owner = Oid(10);
        let extension = self.oid()?;
        let group = ObjectAddress::whole(Extension::DEF.oid, extension);
        let namespace = ObjectAddress::namespace(crate::PG_CATALOG);
        self.insert(&Extension {
            oid: extension,
            extname: name.clone(),
            extowner: owner,
            extnamespace: crate::PG_CATALOG,
            extrelocatable: 0,
            extversion: package.version.clone(),
        })?;
        self.record_dependency(group, namespace, DependencyKind::Normal)?;
        let oid = self.oid()?;
        let language = ObjectAddress::whole(Language::DEF.oid, oid);
        let mut ids = [Oid::INVALID; 3];
        for (slot, (suffix, export, args, result)) in ids.iter_mut().zip(ENTRIES) {
            *slot = self.oid()?;
            let proname = format!("{name}_{suffix}");
            check_name(&proname)?;
            self.insert(&Proc {
                oid: *slot,
                proname,
                pronamespace: crate::PG_CATALOG,
                proowner: owner,
                prolang: Proc::WASM,
                prorettype: result,
                pronargs: if args.is_empty() { 0 } else { 1 },
                proargtypes: args.into(),
                prosrc: export.into(),
                probin: Some(format!("$libdir/{name}")),
                _body: package.digest.to_vec(),
                prosupport: Oid::INVALID,
                proparallel: "u".into(),
                prosecdef: 0,
                proleakproof: 0,
                proacl: None,
                proallargtypes: None,
                proargmodes: None,
                proargnames: None,
                pronargdefaults: 0,
                proargdefaults: None,
                prosqlbody: None,
                proconfig: None,
                provariadic: Oid::INVALID,
                proisstrict: (!args.is_empty()).into(),
                proretset: 0,
                provolatile: Volatility::Volatile,
                prokind: ProcedureKind::Function,
            })?;
            let entry = ObjectAddress::procedure(*slot);
            self.record_dependency(entry, namespace, DependencyKind::Normal)?;
            self.record_dependency(entry, group, DependencyKind::Extension)?;
            self.record_dependency(language, entry, DependencyKind::Normal)?;
        }
        self.insert(&Language {
            oid,
            lanname: name.clone(),
            lanowner: owner,
            lanispl: 1,
            lanpltrusted: 1,
            lanplcallfoid: ids[0],
            laninline: ids[1],
            lanvalidator: ids[2],
            lanacl: None,
        })?;
        self.record_dependency(language, group, DependencyKind::Extension)
    }
}

impl Proc {
    pub(crate) fn language_entry(&self) -> bool {
        self.prolang == Self::WASM
            && self._body.len() == 32
            && matches!(
                self.prosrc.as_str(),
                "call-handler" | "inline-handler" | "validator"
            )
    }
    pub(crate) fn procedural(&self) -> bool {
        self.prolang >= Oid(FIRST)
    }
}

impl Reader<'_> {
    pub(crate) fn language_package(self, row: &Language) -> Result<LanguagePackage, Error> {
        if row.lanispl == 0 || row.lanpltrusted == 0 {
            return Err(Error::InvalidCatalog);
        }
        let mut digest = None;
        for (oid, (suffix, export, args, result)) in
            [row.lanplcallfoid, row.laninline, row.lanvalidator]
                .into_iter()
                .zip(ENTRIES)
        {
            let p = self.require::<Proc>(oid)?;
            let hash: [u8; 32] = p
                ._body
                .as_slice()
                .try_into()
                .map_err(|_| Error::InvalidCatalog)?;
            if !p.language_entry()
                || p.proname != format!("{}_{suffix}", row.lanname)
                || p.prosrc != export
                || p.proargtypes != args
                || p.prorettype != result
                || p.probin != Some(format!("$libdir/{}", row.lanname))
                || p.pronamespace != crate::PG_CATALOG
                || digest.replace(hash).is_some_and(|prev| prev != hash)
            {
                return Err(Error::InvalidCatalog);
            }
        }
        let package = self
            .lookup::<Extension>(Extension::NAME_INDEX, row.lanname.as_bytes())?
            .ok_or(Error::InvalidCatalog)?;
        Ok(LanguagePackage {
            name: row.lanname.clone(),
            version: package.extversion,
            digest: digest.ok_or(Error::InvalidCatalog)?,
        })
    }
}
