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
use crate::rule::InsertAction;

impl CatalogEdit<'_> {
    pub fn stage_insert_rule(
        &self,
        view: TableName<'_>,
        name: &str,
        target: TableName<'_>,
        update: bool,
    ) -> Result<(), Error> {
        check_name(name)?;
        let owner = self.lock_class(view, "v", catalog_storage::ObjectLockMode::AccessExclusive)?;
        let w = self.writer();
        let event = if update { "2" } else { "3" };
        for old in w.read.children::<Rewrite>(Oid(2693), owner.oid)? {
            if old.rulename == name {
                return Err(Error::RuleExists(name.into(), view.table.into()));
            }
            if old.ev_type == event {
                return Err(Error::UnsupportedView);
            }
        }
        let table =
            self.lock_definition(target, &["r", "p"], catalog_storage::ObjectLockMode::RowExclusive)?;
        if owner.oid < Oid(crate::FIRST)
            || table.oid < Oid(crate::FIRST)
            || (owner.relpersistence != "t" && table.relpersistence == "t")
        {
            return Err(Error::UnsupportedView);
        }
        let source = w.read.attributes(owner.oid)?;
        let target = w.read.attributes(table.oid)?;
        let mut columns = target.iter().filter(|a| a.attisdropped == 0);
        let mut attributes = Vec::new();
        for field in source {
            let dest = columns.next().ok_or(Error::UnsupportedView)?;
            if dest.atttypid != field.atttypid
                || dest.atttypmod != field.atttypmod
                || !dest.attgenerated.is_empty()
                || !dest.attidentity.is_empty()
            {
                return Err(Error::UnsupportedView);
            }
            attributes.push(dest.attnum);
        }
        if attributes.is_empty() {
            return Err(Error::UnsupportedView);
        }
        let action = InsertAction {
            target: table.oid,
            attributes,
        };
        let rule = Rewrite {
            oid: w.oid()?,
            rulename: name.into(),
            ev_class: owner.oid,
            ev_type: event.into(),
            ev_enabled: "O".into(),
            is_instead: (!update).into(),
            ev_qual: "<>".into(),
            ev_action: action.encode(),
        };
        w.insert(&rule)?;
        for dep in action.dependencies(&rule)? {
            w.record_dependency(dep.dependent, dep.referenced, dep.kind)?;
        }
        w.invalidate_relation(owner.oid)
    }

    pub fn drop_rule(&self, view: TableName<'_>, name: &str) -> Result<(), Error> {
        let owner = self.lock_definition(view, &["v", "r", "p"], catalog_storage::ObjectLockMode::AccessExclusive)?;
        let w = self.writer();
        let rule = w
            .read
            .lookup::<Rewrite>(Oid(2693), &relation_name_key(owner.oid, name))?
            .ok_or_else(|| Error::MissingRule(name.into(), view.table.into()))?;
        self.dependency_closure(&[ObjectAddress::rule(rule.oid)], DropBehavior::Restrict)?
            .apply()
    }
}
