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

//! Resolve and validate pg_collation entries by name or OID.

use super::*;

impl Resolver<'_, '_> {
    pub fn collation_oid(self, schema: Option<&str>, name: &str) -> Result<Option<Oid>> {
        self.find_in_path(schema, |ns| {
            // Prefer a UTF-8 specific definition over an encoding-independent one.
            for encoding in [6, -1] {
                if let Some(row) = self.reader.collation_by_name(name, encoding, ns)? {
                    if row.collname != name
                        || row.collnamespace != ns
                        || row.collencoding != encoding
                    {
                        return Err(Error::InvalidCatalog);
                    }
                    row.validate()?;
                    return Ok(Some(row.oid));
                }
            }
            Ok(None)
        })
    }

    pub(super) fn check_collation(self, oid: Oid) -> Result<()> {
        self.reader.require::<Collation>(oid)?.validate()
    }
}

impl Collation {
    pub(super) fn validate(&self) -> Result<()> {
        // No fallback for a changed provider, encoding or determinism flag.
        if self.collnamespace != PG_CATALOG
            || self.collencoding != if self.collprovider == "b" { 6 } else { -1 }
            || self.collisdeterministic != 1
            || !sql_types::postgres::COLLATIONS.iter().any(|&(oid, name, provider)| {
                self.oid == oid && self.collname == name && self.collprovider == provider
            })
        {
            return Err(Error::InvalidCatalog);
        }
        Ok(())
    }
}
