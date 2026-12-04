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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Table,
    MockParent,
    Unsupported,
}

#[derive(Clone, Copy)]
pub(crate) struct Dependency {
    pub kind: Kind,
    pub id: u64,
    pub version: i64,
}

pub(crate) struct Version {
    pub id: u64,
    pub version: i64,
}

pub(crate) trait Versions {
    type Error;

    fn dependency(&self, slot: usize) -> Dependency;
    fn load(&mut self, kind: Kind, ids: &[u64]) -> Result<usize, Self::Error>;
    fn version(&self, kind: Kind, slot: usize) -> Version;
}

pub(crate) struct ForeignKeyParent {
    pub id: u64,
    pub mock: bool,
}

pub(crate) trait CreateTableCatalog: Versions {
    fn foreign_key_parent(&self, slot: usize) -> ForeignKeyParent;
    fn load_mock_parent(&mut self, id: u64) -> Result<Option<usize>, Self::Error>;
    fn mock_child_exists(&mut self, slot: usize) -> Result<bool, Self::Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DependencyError<E> {
    Service(E),
    Allocation,
    Unsupported,
    Conflict,
    MissingMockParent,
}

pub(crate) fn check_create_table<C: CreateTableCatalog>(
    catalog: &mut C,
    dependencies: usize,
    foreign_keys: usize,
    replacement: Option<u64>,
) -> Result<(), DependencyError<C::Error>> {
    use DependencyError::*;

    if dependencies == 0 {
        return Ok(());
    }
    for slot in 0..dependencies {
        let dependency = catalog.dependency(slot);
        if dependency.kind != Kind::Unsupported
            && !(0..foreign_keys).any(|slot| {
                let parent = catalog.foreign_key_parent(slot);
                parent.id == dependency.id && parent.mock == (dependency.kind == Kind::MockParent)
            })
        {
            return Err(Conflict);
        }
    }
    check(catalog, dependencies)?;
    if let Some(id) = replacement {
        let children = catalog
            .load_mock_parent(id)
            .map_err(Service)?
            .ok_or(MissingMockParent)?;
        for slot in 0..children {
            if !catalog.mock_child_exists(slot).map_err(Service)? {
                return Err(Conflict);
            }
        }
    }
    Ok(())
}

pub(crate) fn check<V: Versions>(
    catalog: &mut V,
    count: usize,
) -> Result<(), DependencyError<V::Error>> {
    use DependencyError::*;
    use Kind::{MockParent, Table};

    let mut table_ids = Vec::new();
    let mut mock_ids = Vec::new();
    for slot in 0..count {
        let dependency = catalog.dependency(slot);
        let ids = match dependency.kind {
            Table => &mut table_ids,
            MockParent => &mut mock_ids,
            Kind::Unsupported => return Err(Unsupported),
        };
        if !ids.contains(&dependency.id) {
            ids.try_reserve(1).map_err(|_| Allocation)?;
            ids.push(dependency.id);
        }
    }
    let batches = [
        (Table, table_ids.as_slice()),
        (MockParent, mock_ids.as_slice()),
    ];
    for (kind, ids) in batches {
        if !ids.is_empty() && catalog.load(kind, ids).map_err(Service)? != ids.len() {
            return Err(Conflict);
        }
    }
    for slot in 0..count {
        let dependency = catalog.dependency(slot);
        let actual = batches.into_iter().find_map(|(kind, ids)| {
            (0..ids.len())
                .map(|slot| catalog.version(kind, slot))
                .find(|row| row.id == dependency.id)
        });
        if actual.is_none_or(|row| row.version != dependency.version) {
            return Err(Conflict);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Catalog {
        dependencies: Vec<Dependency>,
        tables: Vec<(u64, i64)>,
        mocks: Vec<(u64, i64)>,
        calls: Vec<(Kind, Vec<u64>)>,
        parents: Vec<ForeignKeyParent>,
        replacement: Option<Vec<bool>>,
        replacement_reads: Vec<u64>,
        child_reads: Vec<usize>,
    }

    impl CreateTableCatalog for Catalog {
        fn foreign_key_parent(&self, slot: usize) -> ForeignKeyParent {
            let parent = &self.parents[slot];
            ForeignKeyParent {
                id: parent.id,
                mock: parent.mock,
            }
        }

        fn load_mock_parent(&mut self, id: u64) -> Result<Option<usize>, ()> {
            self.replacement_reads.push(id);
            Ok(self.replacement.as_ref().map(Vec::len))
        }

        fn mock_child_exists(&mut self, slot: usize) -> Result<bool, ()> {
            self.child_reads.push(slot);
            Ok(self.replacement.as_ref().unwrap()[slot])
        }
    }

    impl Versions for Catalog {
        type Error = ();

        fn dependency(&self, slot: usize) -> Dependency {
            self.dependencies[slot]
        }

        fn load(&mut self, kind: Kind, ids: &[u64]) -> Result<usize, ()> {
            self.calls.push((kind, ids.to_vec()));
            Ok(match kind {
                Kind::Table => self.tables.len(),
                Kind::MockParent => self.mocks.len(),
                Kind::Unsupported => unreachable!(),
            })
        }

        fn version(&self, kind: Kind, slot: usize) -> Version {
            let (id, version) = match kind {
                Kind::Table => self.tables[slot],
                Kind::MockParent => self.mocks[slot],
                Kind::Unsupported => unreachable!(),
            };
            Version { id, version }
        }
    }

    #[test]
    fn dependency_batches_deduplicate_and_validate_every_expected_version() {
        use Kind::{MockParent, Table};
        let mut catalog = Catalog {
            dependencies: vec![
                Dependency {
                    kind: MockParent,
                    id: 9,
                    version: 50,
                },
                Dependency {
                    kind: Table,
                    id: 7,
                    version: 12,
                },
                Dependency {
                    kind: Table,
                    id: 7,
                    version: 13,
                },
            ],
            tables: vec![(7, 12)],
            mocks: vec![(9, 50)],
            calls: vec![],
            parents: vec![],
            replacement: None,
            replacement_reads: vec![],
            child_reads: vec![],
        };
        assert_eq!(check(&mut catalog, 3), Err(DependencyError::Conflict));
        assert_eq!(catalog.calls, [(Table, vec![7]), (MockParent, vec![9])]);

        catalog.calls.clear();
        catalog.tables.clear();
        assert_eq!(check(&mut catalog, 3), Err(DependencyError::Conflict));
        assert_eq!(catalog.calls, [(Table, vec![7])]);
    }

    #[test]
    fn dependency_matches_real_table_version_before_mock_and_rejects_unknown_kind() {
        use Kind::{MockParent, Table, Unsupported};
        let mut catalog = Catalog {
            dependencies: vec![
                Dependency {
                    kind: Table,
                    id: 7,
                    version: 12,
                },
                Dependency {
                    kind: MockParent,
                    id: 7,
                    version: 12,
                },
            ],
            tables: vec![(7, 12)],
            mocks: vec![(7, 50)],
            calls: vec![],
            parents: vec![],
            replacement: None,
            replacement_reads: vec![],
            child_reads: vec![],
        };
        assert_eq!(check(&mut catalog, 2), Ok(()));
        catalog.calls.clear();
        catalog.dependencies[1].kind = Unsupported;
        assert_eq!(check(&mut catalog, 2), Err(DependencyError::Unsupported));
        assert!(catalog.calls.is_empty());
    }

    #[test]
    fn create_table_requires_matching_parent_kind_before_versions_and_replacement() {
        let mut catalog = Catalog {
            dependencies: vec![Dependency {
                kind: Kind::MockParent,
                id: 9,
                version: 50,
            }],
            tables: vec![],
            mocks: vec![(9, 51)],
            calls: vec![],
            parents: vec![ForeignKeyParent { id: 9, mock: false }],
            replacement: None,
            replacement_reads: vec![],
            child_reads: vec![],
        };
        assert_eq!(
            check_create_table(&mut catalog, 1, 1, Some(10)),
            Err(DependencyError::Conflict)
        );
        assert!(catalog.calls.is_empty());
        assert!(catalog.replacement_reads.is_empty());

        catalog.parents[0].mock = true;
        assert_eq!(
            check_create_table(&mut catalog, 1, 1, Some(10)),
            Err(DependencyError::Conflict)
        );
        assert_eq!(catalog.calls, [(Kind::MockParent, vec![9])]);
        assert!(catalog.replacement_reads.is_empty());
    }

    #[test]
    fn create_table_checks_replacement_children_in_order_after_dependencies() {
        let mut catalog = Catalog {
            dependencies: vec![Dependency {
                kind: Kind::Table,
                id: 7,
                version: 12,
            }],
            tables: vec![(7, 12)],
            mocks: vec![],
            calls: vec![],
            parents: vec![ForeignKeyParent { id: 7, mock: false }],
            replacement: None,
            replacement_reads: vec![],
            child_reads: vec![],
        };
        assert_eq!(check_create_table(&mut catalog, 0, 0, Some(10)), Ok(()));
        assert!(catalog.replacement_reads.is_empty());
        assert_eq!(
            check_create_table(&mut catalog, 1, 1, Some(10)),
            Err(DependencyError::MissingMockParent)
        );
        assert_eq!(catalog.replacement_reads, [10]);

        catalog.replacement = Some(vec![true, false, true]);
        assert_eq!(
            check_create_table(&mut catalog, 1, 1, Some(10)),
            Err(DependencyError::Conflict)
        );
        assert_eq!(catalog.child_reads, [0, 1]);
        catalog.child_reads.clear();
        catalog.replacement.as_mut().unwrap()[1] = true;
        assert_eq!(check_create_table(&mut catalog, 1, 1, Some(10)), Ok(()));
        assert_eq!(catalog.child_reads, [0, 1, 2]);
    }
}
