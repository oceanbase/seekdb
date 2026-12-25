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

impl CatalogEdit<'_> {
    pub fn drop_rule(&self, view: TableName<'_>, name: &str, behavior: DropBehavior) -> Result<(), Error> {
        let owner = self.lock_definition(view, &["v", "r", "p"], catalog_storage::ObjectLockMode::AccessExclusive)?;
        let w = self.writer();
        let rule = w
            .read
            .lookup::<Rewrite>(Oid(2693), &relation_name_key(owner.oid, name))?
            .ok_or_else(|| Error::MissingRule(name.into(), view.table.into()))?;
        self.dependency_closure(&[ObjectAddress::rule(rule.oid)], behavior)?
            .apply()
    }
}
