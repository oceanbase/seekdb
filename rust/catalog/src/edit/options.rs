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

// pg_class stores a text array. These parameters have scalar, unquoted
// spellings only. Keep untouched entries in their original order.
pub(super) fn apply(
    old: Option<&str>,
    changes: &[RelationOption<'_>],
) -> Result<Option<String>, Error> {
    let mut entries = Vec::new();
    if let Some(array) = old {
        let body = array
            .strip_prefix('{')
            .and_then(|s| s.strip_suffix('}'))
            .ok_or(Error::InvalidCatalog)?;
        for entry in body.split(',') {
            let (name, _) = entry.split_once('=').ok_or(Error::InvalidCatalog)?;
            if !changes.iter().any(|change| change.name == name) {
                entries.push(entry.to_owned());
            }
        }
    }
    for change in changes {
        if let Some(value) = change.value {
            if !change
                .name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c == b'_')
                || !value
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b".+-".contains(&c))
            {
                return Err(Error::InvalidCatalog);
            }
            entries.push(format!("{}={value}", change.name));
        }
    }
    Ok((!entries.is_empty()).then(|| format!("{{{}}}", entries.join(","))))
}

impl CatalogEdit<'_> {
    pub fn alter_options(
        &self,
        name: TableName<'_>,
        changes: &[RelationOption<'_>],
    ) -> Result<(), Error> {
        let mode = catalog_storage::ObjectLockMode::ShareUpdateExclusive;
        let old = self.lock_class(name, "r", mode)?;
        self.update_options(&old, changes)
    }

    pub fn alter_view_options(
        &self,
        name: TableName<'_>,
        changes: &[RelationOption<'_>],
    ) -> Result<(), Error> {
        let view = self.lock_class(name, "v", catalog_storage::ObjectLockMode::AccessExclusive)?;
        if changes.iter().any(|option| option.name == "check_option" && option.value.is_some()) {
            let (query, _) = self.writer().read.view_definition(&view)?;
            crate::ViewMapping::validate_check(self.writer().read, &query)?;
        }
        self.update_options(&view, changes)
    }

    fn update_options(&self, old: &Class, changes: &[RelationOption<'_>]) -> Result<(), Error> {
        let options = apply(old.reloptions.as_deref(), changes)?;
        if options != old.reloptions {
            let mut next = old.clone();
            next.reloptions = options;
            self.writer().change(Some(old), Some(&next))?;
        }
        Ok(())
    }
}
