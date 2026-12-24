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

//! Metadata and authorization for the DML rewriter.

use crate::rows::{Access, BindingId};
use crate::write::{ModifyTarget, WriteTable, WriteView};
use rewrite::write::{Catalog, Source};

impl Catalog for Access<'_> {
    type Table = WriteTable<BindingId>;
    type Target = catalog::ActionTarget;
    type View = WriteView;
    type Error = error::Error;

    fn source<'a>(&self, table: &'a Self::Table) -> error::Result<Source<'a, WriteView>> {
        let ModifyTarget::Table(id) = &table.handle else {
            // Non-table writes use the dedicated view path.
            return Ok(Source { relation: table.catalog.id, has_rules: false, views: &[] });
        };
        let base = self.resolve(id)?;
        Ok(Source { relation: base.oid(), has_rules: base.has_rules, views: &table.views })
    }

    fn rules(&self, relation: catalog::Oid, kind: query::WriteKind) -> error::Result<Vec<catalog::WriteRule>> {
        self.resolver()?.dml_rules(relation, kind).map_err(Into::into)
    }

    fn open(&self, rule: &mut catalog::RuleAction) -> error::Result<Self::Table> {
        let table = self.action_table(rule)?;
        let resolver = self.resolver()?;
        let mut calls = std::collections::BTreeSet::new();
        rule.statement.for_each_expr_mut(|expr| calls.extend(expr.called_functions()));
        for oid in calls {
            resolver.require_execute(oid)?;
        }
        if let Some(grants) = &table.access {
            crate::write::check_write_columns(grants, &rule.statement, &table.catalog)?;
        }
        Ok(table)
    }
}
