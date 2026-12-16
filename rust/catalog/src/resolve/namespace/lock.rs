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

//! Resolve the relations covered by an explicit LOCK statement on one snapshot.
use super::*;
use catalog_storage::ObjectLockMode;
use sql_types::postgres::acl::Privileges;
use std::collections::{BTreeSet, VecDeque};

fn allowed(mode: ObjectLockMode) -> Privileges {
    use ObjectLockMode::*;
    let strong = Privileges::MAINTAIN
        .union(Privileges::UPDATE)
        .union(Privileges::DELETE)
        .union(Privileges::TRUNCATE);
    match mode {
        AccessShare => strong.union(Privileges::INSERT).union(Privileges::SELECT),
        RowShare | RowExclusive => strong.union(Privileges::INSERT),
        _ => strong,
    }
}

impl ResolvedRelation<'_, '_> {
    pub fn lock_targets(&self, actor: Oid, mode: ObjectLockMode, only: bool) -> Result<Vec<Oid>> {
        let rights = allowed(mode);
        let mut targets = Vec::new();
        let mut visited = BTreeSet::new();
        let mut expanded = BTreeSet::new();
        let mut queue = VecDeque::from([(self.class.clone(), only, Some(actor))]);
        while let Some((class, only, role)) = queue.pop_front() {
            if !matches!(class.relkind.as_str(), "r" | "p" | "v") {
                return Err(Error::WrongObjectType);
            }
            // Check every named reference, even if an earlier inheritance
            // path already included this relation in the lock set.
            if let Some(role) = role {
                if self
                    .reader
                    .relation_rights(&class, role)?
                    .intersection(rights)
                    .is_empty()
                {
                    return Err(class.permission_denied());
                }
            }
            if visited.insert(class.oid) {
                targets.push(class.oid);
            }
            if only && class.relkind != "v" || !expanded.insert(class.oid) {
                continue;
            }
            if class.relkind == "v" && SystemView::from_oid(class.oid).is_none() {
                let role = self.effective_actor(actor, Some(class.oid))?;
                let (query, _) = self.reader.view_definition(&class)?;
                let mut sources = Vec::new();
                query.relation_sources(&mut sources);
                for (oid, only) in sources {
                    queue.push_back((self.reader.require::<Class>(oid)?, only, Some(role)));
                }
            } else if class.relkind == "p" || class.relhassubclass != 0 {
                let mut links = self.reader.children::<Inheritance>(Oid(2187), class.oid)?;
                links.sort_unstable_by_key(|link| link.inhrelid);
                for link in links {
                    // The privilege on the parent covers inherited rows.
                    queue.push_back((self.reader.require::<Class>(link.inhrelid)?, false, None));
                }
            }
        }
        Ok(targets)
    }
}
