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
use sql_types::postgres::acl::Privileges;
use catalog_storage::ObjectLockMode::AccessExclusive;
use std::collections::BTreeMap;

pub struct TruncateTargets {
    pub tables: Vec<TableEdit>,
    pub triggers: Vec<Oid>,
    pub(super) sequences: Vec<Class>,
    pub cascaded: Vec<String>,
}

impl CatalogEdit<'_> {
    pub fn truncate_targets(
        &self,
        names: &[(TableName<'_>, bool)],
        restart: bool,
        cascade: bool,
    ) -> Result<TruncateTargets, Error> {
        let read = self.writer().read;
        let mut roots = BTreeMap::new();
        let mut requested = Vec::new();
        for &(name, only) in names {
            let class = self
                .relation_target(read, name)?
                .ok_or(Error::TableNotFound)?;
            if only && class.relkind == "p" {
                return Err(Error::TruncateOnlyParent);
            }
            requested.push(class.oid);
            roots
                .entry(class.oid)
                .and_modify(|(_, prev)| *prev &= only)
                .or_insert((name, only));
        }
        let mut targets = BTreeMap::new();
        for (oid, (name, only)) in roots {
            let root = self.lock_with_privilege(name, &["r", "p"], AccessExclusive, Privileges::TRUNCATE)?;
            if root.oid != oid {
                return Err(Error::TableNotFound);
            }
            if only {
                targets.insert(oid, root);
            } else {
                for member in self.lock_hierarchy_with(root, AccessExclusive, |_| Ok(()))? {
                    targets.insert(member.oid, member);
                }
            }
        }

        // Check a complete generation at once so that cycles, self references
        // and multiple paths to the same referencing table are harmless.
        // RESTRICT reports the first offending table in statement order,
        // independently of the order in which we acquired its locks.
        let mut seen = std::collections::BTreeSet::new();
        let mut wave = requested.into_iter().chain(targets.keys().copied())
            .filter(|oid| seen.insert(*oid)).collect::<Vec<_>>();
        let mut triggers = Vec::new();
        let mut cascaded = Vec::new();
        while !wave.is_empty() {
            let mut next = BTreeMap::new();
            for oid in wave.drain(..) {
                if targets[&oid].relhastriggers != 0 {
                    triggers.push(oid);
                }
                let mut references = read.children::<Constraint>(Oid(5003), oid)?;
                // A direct leaf truncate can remove keys referenced through
                // any ancestor, even though the other leaves stay intact.
                for parent in read.partition_parents(&targets[&oid])? {
                    if !targets.contains_key(&parent.oid) {
                        references.extend(read.children::<Constraint>(Oid(5003), parent.oid)?);
                    }
                }
                references.sort_unstable_by_key(|fk| fk.conrelid);
                for fk in references {
                    if targets.contains_key(&fk.conrelid) {
                        continue;
                    }
                    let class = read.require::<Class>(fk.conrelid)?;
                    if !cascade {
                        return Err(Error::TruncateReferenced {
                            referencing: class.relname,
                            referenced: targets[&oid].relname.clone(),
                        });
                    }
                    next.insert(class.oid, class);
                }
            }
            for (oid, class) in next {
                if targets.contains_key(&oid) {
                    continue;
                }
                let ns = read.require::<Namespace>(class.relnamespace)?;
                let root = self.lock_with_privilege(
                    TableName {
                        schema: &ns.nspname,
                        table: &class.relname,
                    },
                    &["r", "p"],
                    AccessExclusive,
                    Privileges::TRUNCATE,
                )?;
                if oid != root.oid {
                    return Err(Error::TableNotFound);
                }
                let members = if root.relkind == "p" {
                    self.lock_hierarchy_with(root, AccessExclusive, |_| Ok(()))?
                } else {
                    vec![root]
                };
                for member in members {
                    if let std::collections::btree_map::Entry::Vacant(entry) =
                        targets.entry(member.oid)
                    {
                        wave.push(member.oid);
                        cascaded.push(member.relname.clone());
                        entry.insert(member);
                    }
                }
            }
        }
        let mut tables = Vec::new();
        for class in targets.values().filter(|class| class.relkind == "r") {
            let ns = read.require::<Namespace>(class.relnamespace)?;
            tables.push(self.open_locked(class.clone(), &ns.nspname)?);
        }
        let sequences = if restart {
            self.lock_owned_sequences(targets.keys().copied())?
        } else {
            Vec::new()
        };
        Ok(TruncateTargets {
            tables,
            triggers,
            sequences,
            cascaded,
        })
    }
}
