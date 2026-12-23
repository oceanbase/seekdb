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

//! Catalog definition of a permissive FOR ALL policy for PUBLIC.
//! Defining a policy does not enable row security on a table.

use super::*;
use crate::DependencyEdge;
use catalog_storage::ObjectLockMode;
use query::{Expr, codec};

impl Policy {
    pub(crate) fn dependencies(
        &self,
        refs: &codec::References,
    ) -> Result<Vec<DependencyEdge>, Error> {
        let dependent = ObjectAddress::whole(Self::DEF.oid, self.oid);
        // The policy belongs to the table, but a referenced column or type
        // can only be dropped with CASCADE while the policy still uses it.
        let mut edges = DependencyEdge::references(dependent, refs, None)?;
        edges.push(DependencyEdge {
            dependent,
            referenced: ObjectAddress::relation(self.polrelid),
            kind: DependencyKind::Auto,
        });
        Ok(edges)
    }
}

impl CatalogEdit<'_> {
    pub fn create_policy(
        &self,
        table: TableName<'_>,
        version: RelationVersion,
        name: &str,
        condition: Expr,
    ) -> Result<(), Error> {
        check_name(name)?;
        let class = self.lock_alteration_root(table, version, ObjectLockMode::AccessExclusive)?;
        let w = self.writer();
        if w.read
            .lookup::<Policy>(Oid(3258), &relation_name_key(class.oid, name))?
            .is_some()
        {
            return Err(Error::MemberExists("policy", name.into()));
        }
        let mut refs = codec::References::default();
        let predicate = crate::expression::store_expressions(
            &w.read.resolver(),
            class.oid,
            vec![condition],
            &mut refs,
        )?
        .ok_or(Error::InvalidCatalog)?;
        self.lock_references(&refs)?;
        let policy = Policy {
            oid: w.oid()?,
            polrelid: class.oid,
            polname: name.into(),
            polcmd: "*".into(),
            polpermissive: 1,
            polroles: "{0}".into(),
            polqual: predicate,
            polwithcheck: None,
        };
        w.change(None, Some(&policy))?;
        for edge in policy.dependencies(&refs)? {
            w.record_dependency(edge.dependent, edge.referenced, edge.kind)?;
        }
        Ok(())
    }
}
