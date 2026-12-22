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
use catalog_storage::{ObjectLockKind, ObjectLockMode};

impl CatalogEdit<'_> {
    pub fn create_extension(
        &self,
        name: &str,
        schema: &str,
        version: &str,
        relocatable: bool,
    ) -> Result<Oid, Error> {
        check_name(name)?;
        let w = self.writer();
        let namespace = self.creation_namespace(w.read, schema)?;
        let oid = w.oid()?;
        w.change_owned(
            None,
            Some(&Extension {
                oid,
                extname: name.into(),
                extowner: self.actor,
                extnamespace: namespace.oid,
                extversion: version.into(),
                extrelocatable: relocatable.into(),
            }),
        )?;
        w.record_dependency(
            ObjectAddress::whole(Extension::DEF.oid, oid),
            ObjectAddress::namespace(namespace.oid),
            DependencyKind::Normal,
        )?;
        Ok(oid)
    }

    pub(super) fn lock_extension(&self, oid: Oid) -> Result<Extension, Error> {
        let row = self.writer().read.require::<Extension>(oid)?;
        self.lock_record(
            &row,
            ObjectLockKind::SchemaMember,
            ObjectLockMode::AccessExclusive,
        )?;
        Ok(row)
    }

    pub fn extension_for_drop(&self, oid: Oid) -> Result<ObjectAddress, Error> {
        let row = self.lock_extension(oid)?;
        if !self
            .writer()
            .read
            .role_privilege(self.actor, row.extowner, "USAGE")?
        {
            return Err(Error::NotOwner("extension", row.extname));
        }
        Ok(ObjectAddress::whole(Extension::DEF.oid, oid))
    }
}
