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
use sql_types::postgres::acl::Privileges;

pub enum ExtensionDeclaration {
    Skipped,
    Existing,
    Unavailable,
}

impl Extension {
    pub(crate) fn plpgsql() -> Self {
        Self {
            oid: Oid(13807),
            extname: "plpgsql".into(),
            extowner: role::SUPERUSER,
            extnamespace: crate::PG_CATALOG,
            extrelocatable: 0,
            extversion: "1.0".into(),
        }
    }
}

impl CatalogEdit<'_> {
    pub fn declare_extension(&self, name: &str, if_absent: bool) -> Result<ExtensionDeclaration, Error> {
        let read = self.writer().read;
        if read.lookup::<Extension>(Extension::NAME_INDEX, name.as_bytes())?.is_some() {
            return Ok(ExtensionDeclaration::Existing);
        }
        // A compatibility declaration must not claim the name or create
        // owner dependencies that could outlive a future real installation.
        if if_absent && matches!(name, "vector" | "uuid-ossp" | "pg_trgm" | "pgcrypto") {
            read.require_database(self.actor, Privileges::CREATE)?;
            return Ok(ExtensionDeclaration::Skipped);
        }
        Ok(ExtensionDeclaration::Unavailable)
    }
}
