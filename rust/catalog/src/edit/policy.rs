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
use crate::DependencyEdge;
use catalog_storage::ObjectLockMode::AccessExclusive;
use query::codec;

impl CatalogEdit<'_> {
    pub fn set_row_security(&self, table: TableName<'_>, enabled: bool) -> Result<(), Error> {
        let class = self.lock_definition(table, &["r", "p"], AccessExclusive)?;
        let mut next = class.clone();
        next.relrowsecurity = enabled.into();
        self.writer().change(Some(&class), Some(&next))
    }

    pub fn force_row_security(&self, table: TableName<'_>, forced: bool) -> Result<(), Error> {
        let class = self.lock_definition(table, &["r", "p"], AccessExclusive)?;
        let mut next = class.clone();
        next.relforcerowsecurity = forced.into();
        self.writer().change(Some(&class), Some(&next))
    }

    pub fn create_policy(
        &self,
        table: TableName<'_>,
        name: &str,
        roles: &[Oid],
        command: &str,
        permissive: bool,
        using: Option<query::Expr>,
        check: Option<crate::PolicyCheck<'_>>,
    ) -> Result<(), Error> {
        let class = self.lock_definition(table, &["r", "p"], AccessExclusive)?;
        let w = self.writer();
        check_name(name)?;
        if w.read
            .children::<Policy>(Oid(3258), class.oid)?
            .iter()
            .any(|p| p.polname == name)
        {
            return Err(Error::MemberExists("policy", name.into()));
        }
        let oid = w.oid()?;
        let object = ObjectAddress::whole(Policy::DEF.oid, oid);
        let mut dependencies = std::collections::BTreeSet::new();
        let mut encode = |check: Option<crate::PolicyCheck<'_>>| -> Result<String, Error> {
            let (bytes, refs) = match check {
                None => return Ok(String::new()),
                Some(crate::PolicyCheck::Expression(expr)) =>
                    codec::encode_expressions(class.oid, vec![expr], &w.read.resolver()),
                Some(crate::PolicyCheck::Query(query)) => codec::encode_definition(*query, &w.read.resolver()),
            }.map_err(|_| Error::UnsupportedConstraint)?;
            self.lock_references(&refs)?;
            for edge in DependencyEdge::references(object, &refs, Some(class.oid))? {
                dependencies.insert(edge.referenced);
            }
            String::from_utf8(bytes).map_err(|_| Error::InvalidCatalog)
        };
        w.insert(&Policy {
            oid,
            polname: name.into(),
            polrelid: class.oid,
            polcmd: command.into(),
            polpermissive: permissive.into(),
            polroles: format!(
                "{{{}}}",
                roles
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            polqual: encode(using.map(crate::PolicyCheck::Expression))?,
            polwithcheck: encode(check)?,
        })?;
        let members = roles
            .iter()
            .copied()
            .filter(|id| *id != Oid::INVALID)
            .collect();
        w.add_role_edges(w.read.db, object, members, "r")?;
        let owner = ObjectAddress::relation(class.oid);
        w.record_dependency(object, owner, DependencyKind::Auto)?;
        for reference in dependencies {
            if reference != owner {
                w.record_dependency(object, reference, DependencyKind::Normal)?;
            }
        }
        Ok(())
    }

    pub fn policy_for_drop(
        &self,
        table: TableName<'_>,
        name: &str,
    ) -> Result<ObjectAddress, Error> {
        let class = self.lock_definition(table, &["r", "p"], AccessExclusive)?;
        let row = self
            .writer()
            .read
            .children::<Policy>(Oid(3258), class.oid)?
            .into_iter()
            .find(|p| p.polname == name)
            .ok_or_else(|| Error::MissingMember("policy", name.into()))?;
        Ok(ObjectAddress::whole(Policy::DEF.oid, row.oid))
    }
}
