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

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DependencyError<E> {
    Service(E),
    Allocation,
    Unsupported,
    Conflict,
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
        };
        assert_eq!(check(&mut catalog, 2), Ok(()));
        catalog.calls.clear();
        catalog.dependencies[1].kind = Unsupported;
        assert_eq!(check(&mut catalog, 2), Err(DependencyError::Unsupported));
        assert!(catalog.calls.is_empty());
    }
}
