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

use crate::{Ddl, DropBehavior};
use catalog::{Oid, TableName};
use sql_types::SqlType;

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub fn create_shell(&self, name: TableName<'_>) -> error::Result<Oid> {
        self.execute(|catalog| Ok(catalog.create_shell(name)?))
    }

    pub fn create_io_function(&self, name: TableName<'_>, arg: Oid, result: Oid, symbol: &str, library: Option<&str>) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.create_io_function(name,arg,result,symbol,library)?))
    }

    pub fn complete_base_type(&self, id: Oid, input: Oid, output: Oid, layout: catalog::BaseLayout) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.complete_base_type(id,input,output,layout)?))
    }

    pub fn create_domain(
        &self,
        name: TableName<'_>,
        base: SqlType,
        default: Option<query::Expr>,
        checks: Vec<catalog::DomainCheck>,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_domain(name, base, default, checks)?))
    }

    pub fn comment_domain(
        &self, oid: Oid, constraint: Option<&str>, text: Option<&str>,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_domain_comment(oid, constraint, text)?))
    }

    pub fn drop_domain_not_null(&self, oid: Oid) -> error::Result<()> {
        self.execute(|catalog| {
            if let Some(target) = catalog.domain_not_null_for_drop(oid)? {
                self.delete_objects(&catalog, &[target], DropBehavior::Restrict, &mut [])?;
            }
            Ok(())
        })
    }

    pub fn change_domain_default(&self, oid: Oid, value: Option<query::Expr>) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_domain_default(oid, value)?))
    }

    pub fn add_domain_check(&self, oid: Oid, check: catalog::DomainCheck) -> error::Result<()> {
        self.execute(|catalog| self.scan_domain(catalog.stage_domain_check(oid, check)?))
    }

    pub fn rename_domain_constraint(&self, oid: Oid, from: &str, to: &str) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.rename_domain_constraint(oid, from, to)?))
    }

    pub fn validate_domain_check(&self, oid: Oid, name: &str) -> error::Result<()> {
        self.execute(|catalog| self.scan_domain(catalog.stage_domain_validation(oid, name)?))
    }

    pub fn drop_domain_check(
        &self, oid: Oid, name: &str, behavior: DropBehavior, if_exists: bool,
    ) -> error::Result<bool> {
        self.execute(|catalog| {
            let Some(target) = catalog.domain_check_for_drop(oid, name, if_exists)? else {
                return Ok(false);
            };
            self.delete_objects(&catalog, &[target], behavior, &mut [])?;
            Ok(true)
        })
    }

    fn scan_domain(&self, validation: Option<catalog::DomainValidation>) -> error::Result<()> {
        let Some(validation) = validation else { return Ok(()) };
        for (table, slots) in validation.scans {
            let source = self.storage.read(table.leaf()?.base.tablet)?;
            let mut rows = row_store::scan(table.codec(), &source, None, None)?;
            while let Some(row) = rows.advance()? {
                for &slot in &slots {
                    let value = &row.values()[slot];
                    let violation = match &validation.check {
                        Some(check) if !check.accepts_domain_value(value, self.notice)? =>
                            catalog::Error::InvalidDomainData,
                        None if value.is_null() => catalog::Error::NullDomainData,
                        _ => continue,
                    };
                    let column = &table.codec().columns()[slot].name;
                    return Err(violation(String::from_utf8_lossy(column).into_owned(), table.name.clone()).into());
                }
            }
        }
        Ok(())
    }

    pub fn create_range(&self, name: TableName<'_>, spec: catalog::RangeSpec<'_>) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_range(name, spec)?))
    }

    pub fn add_enum_value(
        &self, oid: Oid, label: &str, neighbor: Option<(&str, bool)>, if_absent: bool,
    ) -> error::Result<Option<Oid>> {
        self.execute(|catalog| Ok(catalog.add_enum_value(oid, label, neighbor, if_absent)?))
    }

    pub fn rename_enum_value(&self, oid: Oid, old: &str, new: &str) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.rename_enum_value(oid, old, new)?))
    }

    pub fn create_enum(&self, name: TableName<'_>, labels: &[&str]) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_enum(name, labels)?))
    }

    pub fn drop_types(
        &self,
        mut oids: Vec<Oid>,
        behavior: DropBehavior,
        domain: bool,
        path: catalog::SearchPath<'_>,
    ) -> error::Result<Vec<String>> {
        // Lock in canonical order. A dependency between two explicit
        // targets is satisfied by the same DROP, even under RESTRICT.
        oids.sort_unstable();
        oids.dedup();
        self.execute(|catalog| {
            let targets = oids.into_iter()
                .map(|oid| catalog.type_for_drop(oid, domain))
                .collect::<Result<Vec<_>, _>>()?;
            self.delete_with_notices(&catalog, &targets, behavior, &mut [], path)
        })
    }
}
