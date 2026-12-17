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

//! Database-wide foreign-data wrappers and servers without handlers.
use super::*;
use catalog_storage::{
    ObjectLockKind::SchemaMember,
    ObjectLockMode::{AccessExclusive, AccessShare},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ForeignObject {
    Wrapper,
    Server,
}

impl ForeignObject {
    pub fn label(self) -> &'static str {
        match self {
            Self::Wrapper => "foreign-data wrapper",
            Self::Server => "server",
        }
    }
}

impl CatalogEdit<'_> {
    pub fn create_foreign_object(&self, name: &str, wrapper: Option<&str>) -> Result<(), Error> {
        check_name(name)?;
        let w = self.writer();
        if !self.superuser()? {
            return Err(Error::PermissionDenied(if wrapper.is_some() {
                "create server"
            } else {
                "create foreign-data wrapper"
            }));
        }
        if let Some(wrapper) = wrapper {
            if w.read
                .lookup::<ForeignServer>(Oid(549), name.as_bytes())?
                .is_some()
            {
                return Err(Error::MemberExists("server", name.into()));
            }
            let fdw = w
                .read
                .lookup::<ForeignDataWrapper>(Oid(548), wrapper.as_bytes())?
                .ok_or_else(|| Error::MissingMember("foreign-data wrapper", wrapper.into()))?;
            self.lock_record(&fdw, SchemaMember, AccessShare)?;
            let oid = w.oid()?;
            w.change_owned(
                None,
                Some(&ForeignServer {
                    oid,
                    srvname: name.into(),
                    srvowner: self.actor,
                    srvfdw: fdw.oid,
                    srvtype: None,
                    srvversion: None,
                    srvacl: None,
                    srvoptions: None,
                }),
            )?;
            w.record_dependency(
                ObjectAddress::whole(ForeignServer::DEF.oid, oid),
                ObjectAddress::whole(ForeignDataWrapper::DEF.oid, fdw.oid),
                DependencyKind::Normal,
            )
        } else {
            if w.read
                .lookup::<ForeignDataWrapper>(Oid(548), name.as_bytes())?
                .is_some()
            {
                return Err(Error::MemberExists("foreign-data wrapper", name.into()));
            }
            w.change_owned(
                None,
                Some(&ForeignDataWrapper {
                    oid: w.oid()?,
                    fdwname: name.into(),
                    fdwowner: self.actor,
                    fdwhandler: Oid::INVALID,
                    fdwvalidator: Oid::INVALID,
                    fdwacl: None,
                    fdwoptions: None,
                }),
            )
        }
    }

    pub fn lock_foreign_object(
        &self,
        kind: ForeignObject,
        name: &str,
    ) -> Result<Option<ObjectAddress>, Error> {
        let read = self.writer().read;
        let (address, owner) = match kind {
            ForeignObject::Wrapper => {
                let Some(row) = read.lookup::<ForeignDataWrapper>(Oid(548), name.as_bytes())?
                else {
                    return Ok(None);
                };
                self.lock_record(&row, SchemaMember, AccessExclusive)?;
                (
                    ObjectAddress::whole(ForeignDataWrapper::DEF.oid, row.oid),
                    row.fdwowner,
                )
            }
            ForeignObject::Server => {
                let Some(row) = read.lookup::<ForeignServer>(Oid(549), name.as_bytes())? else {
                    return Ok(None);
                };
                self.lock_record(&row, SchemaMember, AccessExclusive)?;
                (
                    ObjectAddress::whole(ForeignServer::DEF.oid, row.oid),
                    row.srvowner,
                )
            }
        };
        if !self.superuser()? && owner != self.actor {
            return Err(Error::NotOwner(kind.label(), name.into()));
        }
        Ok(Some(address))
    }
}
