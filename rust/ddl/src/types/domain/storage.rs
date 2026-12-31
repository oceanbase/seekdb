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

use crate::host::{Execution, StatementAccess};
use crate::{Ddl, DropBehavior};
use catalog::{Oid, TableName};
use sql_types::SqlType;

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(super) fn create_domain(
        &self,
        name: TableName<'_>,
        base: SqlType,
        default: Option<query::Expr>,
        checks: Vec<catalog::DomainCheck>,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_domain(name, base, default, checks)?))
    }

    pub(crate) fn comment_domain(
        &self, oid: Oid, constraint: Option<&str>, text: Option<&str>,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_domain_comment(oid, constraint, text)?))
    }

    pub(super) fn drop_domain_not_null(&self, oid: Oid) -> error::Result<()> {
        self.execute(|catalog| {
            if let Some(target) = catalog.domain_not_null_for_drop(oid)? {
                self.delete_objects(&catalog, &[target], DropBehavior::Restrict, &mut [])?;
            }
            Ok(())
        })
    }

    pub(super) fn change_domain_default(&self, oid: Oid, value: Option<query::Expr>) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.stage_domain_default(oid, value)?))
    }

    pub(super) fn add_domain_check(
        &self, runtime: &impl Execution, oid: Oid, check: catalog::DomainCheck,
    ) -> error::Result<()> {
        self.execute(|catalog| self.scan_domain(runtime, catalog.stage_domain_check(oid, check)?))
    }

    pub(super) fn rename_domain_constraint(&self, oid: Oid, from: &str, to: &str) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.rename_domain_constraint(oid, from, to)?))
    }

    pub(super) fn validate_domain_check(
        &self, runtime: &impl Execution, oid: Oid, name: &str,
    ) -> error::Result<()> {
        self.execute(|catalog| self.scan_domain(runtime, catalog.stage_domain_validation(oid, name)?))
    }

    pub(super) fn drop_domain_check(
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

    fn scan_domain(
        &self, runtime: &impl Execution, validation: Option<catalog::DomainValidation>,
    ) -> error::Result<()> {
        let Some(validation) = validation else { return Ok(()) };
        // Reuse the statement's identity and routine services for every row,
        // just as when enforcing the same constraint on new writes.
        runtime.access()?.with_evaluator(|evaluator| {
            let calls = evaluator.row_calls();
            for (table, slots) in validation.scans {
                let source = self.storage.read(table.leaf()?.base.tablet)?;
                let mut rows = row_store::scan(table.codec(), &source, None, None)?;
                while let Some(row) = rows.advance()? {
                    for &slot in &slots {
                        let value = &row.values()[slot];
                        let violation = match &validation.check {
                            Some(check) if !check.accepts_domain_value(value, self.notice, calls)? =>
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
        })
    }
}
