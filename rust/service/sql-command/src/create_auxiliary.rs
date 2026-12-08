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

#[derive(Clone, Copy)]
pub(crate) enum GlobalIndexFamily {
    Ordinary,
    FullText,
    Other,
}

pub(crate) struct IndexFacts {
    pub family: GlobalIndexFamily,
    pub table_partitioned: bool,
    pub index_partitioned: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum IndexLayout {
    Build,
    BuildLocalStorage,
    UseResolvedColumns,
}

impl IndexFacts {
    fn layout(self) -> IndexLayout {
        use GlobalIndexFamily::*;
        match (
            self.family,
            self.table_partitioned || self.index_partitioned,
        ) {
            (Ordinary | FullText, false) => IndexLayout::BuildLocalStorage,
            (Ordinary, true) => IndexLayout::UseResolvedColumns,
            (FullText | Other, _) => IndexLayout::Build,
        }
    }
}

pub(crate) struct LobFacts {
    pub has_columns: bool,
    pub has_auxiliary: bool,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum LobBuild {
    Declared,
    Discovered,
}

pub(crate) trait Catalog {
    type Error;

    fn lob_facts(&self) -> Result<LobFacts, Self::Error>;
    fn reserve_ids(&mut self, count: usize) -> Result<(), Self::Error>;
    fn index_facts(&self, slot: usize) -> IndexFacts;
    fn build_index(&mut self, slot: usize, layout: IndexLayout) -> Result<(), Self::Error>;
    fn build_lob(&mut self, build: LobBuild) -> Result<(), Self::Error>;
}

pub(crate) fn generate<C: Catalog>(catalog: &mut C, indexes: usize) -> Result<(), C::Error> {
    let initial_lob = catalog.lob_facts()?.has_columns;
    catalog.reserve_ids(indexes + if initial_lob { 2 } else { 0 })?;
    for slot in 0..indexes {
        let layout = catalog.index_facts(slot).layout();
        catalog.build_index(slot, layout)?;
    }
    if initial_lob {
        catalog.build_lob(LobBuild::Declared)?;
    }
    let lob = catalog.lob_facts()?;
    if !lob.has_auxiliary && lob.has_columns {
        catalog.reserve_ids(2)?;
        catalog.build_lob(LobBuild::Discovered)?;
    }
    Ok(())
}

pub(crate) struct StoredIndex {
    pub recycled: bool,
    pub available: bool,
}

pub(crate) struct IndexRoleFacts {
    pub shared: bool,
    pub domain: bool,
    pub component: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum CopyIndexRole {
    Shared,
    Domain,
    Component,
    Ordinary,
}

impl IndexRoleFacts {
    fn role(self) -> CopyIndexRole {
        if self.shared {
            CopyIndexRole::Shared
        } else if self.domain {
            CopyIndexRole::Domain
        } else if self.component {
            CopyIndexRole::Component
        } else {
            CopyIndexRole::Ordinary
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum CopyAuxiliaryError<E> {
    Service(E),
    MissingIndex,
}

pub(crate) trait CopyAuxiliaryCatalog {
    type Error;

    fn load_indexes(&mut self) -> Result<usize, Self::Error>;
    fn has_lob_columns(&self) -> bool;
    fn reserve_ids(&mut self, count: usize) -> Result<(), Self::Error>;
    fn lookup_index(&mut self, slot: usize) -> Result<Option<StoredIndex>, Self::Error>;
    fn copy_index(&mut self) -> Result<IndexRoleFacts, Self::Error>;
    fn append_index(&mut self, role: CopyIndexRole) -> Result<(), Self::Error>;
    fn assemble_domain_indexes(&mut self) -> Result<(), Self::Error>;
    fn build_lob(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn copy_auxiliaries<C: CopyAuxiliaryCatalog>(
    catalog: &mut C,
) -> Result<(), CopyAuxiliaryError<C::Error>> {
    use CopyAuxiliaryError::{MissingIndex, Service};
    let count = catalog.load_indexes().map_err(Service)?;
    let lob_ids = if catalog.has_lob_columns() { 2 } else { 0 };
    catalog.reserve_ids(count + lob_ids).map_err(Service)?;
    let mut has_domain = false;
    for slot in 0..count {
        let index = catalog
            .lookup_index(slot)
            .map_err(Service)?
            .ok_or(MissingIndex)?;
        if index.recycled || !index.available {
            continue;
        }
        let role = catalog.copy_index().map_err(Service)?.role();
        catalog.append_index(role).map_err(Service)?;
        has_domain |= role == CopyIndexRole::Domain;
    }
    if has_domain {
        catalog.assemble_domain_indexes().map_err(Service)?;
    }
    if catalog.has_lob_columns() {
        catalog.build_lob().map_err(Service)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Eq, PartialEq)]
    enum CopyEffect {
        Reserve(usize),
        Read(usize),
        Copy(usize),
        Append(CopyIndexRole),
        Assemble,
        Lob,
    }

    #[derive(Default)]
    struct CopyFixture {
        slot: usize,
        missing: Option<usize>,
        calls: Vec<CopyEffect>,
    }

    impl CopyAuxiliaryCatalog for CopyFixture {
        type Error = ();

        fn load_indexes(&mut self) -> Result<usize, ()> {
            Ok(4)
        }

        fn has_lob_columns(&self) -> bool {
            true
        }

        fn reserve_ids(&mut self, count: usize) -> Result<(), ()> {
            self.calls.push(CopyEffect::Reserve(count));
            Ok(())
        }

        fn lookup_index(&mut self, slot: usize) -> Result<Option<StoredIndex>, ()> {
            self.slot = slot;
            self.calls.push(CopyEffect::Read(slot));
            Ok((self.missing != Some(slot)).then_some(StoredIndex {
                recycled: false,
                available: slot != 0,
            }))
        }

        fn copy_index(&mut self) -> Result<IndexRoleFacts, ()> {
            self.calls.push(CopyEffect::Copy(self.slot));
            Ok(IndexRoleFacts {
                shared: self.slot == 1,
                domain: self.slot <= 2,
                component: true,
            })
        }

        fn append_index(&mut self, role: CopyIndexRole) -> Result<(), ()> {
            self.calls.push(CopyEffect::Append(role));
            Ok(())
        }

        fn assemble_domain_indexes(&mut self) -> Result<(), ()> {
            self.calls.push(CopyEffect::Assemble);
            Ok(())
        }

        fn build_lob(&mut self) -> Result<(), ()> {
            self.calls.push(CopyEffect::Lob);
            Ok(())
        }
    }

    #[test]
    fn like_copies_available_indexes_and_assembles_domains_before_lobs() {
        use CopyEffect::*;
        use CopyIndexRole::*;
        let mut catalog = CopyFixture::default();
        assert_eq!(copy_auxiliaries(&mut catalog), Ok(()));
        assert_eq!(
            catalog.calls,
            [
                Reserve(6),
                Read(0),
                Read(1),
                Copy(1),
                Append(Shared),
                Read(2),
                Copy(2),
                Append(Domain),
                Read(3),
                Copy(3),
                Append(Component),
                Assemble,
                Lob,
            ]
        );

        let mut catalog = CopyFixture {
            missing: Some(2),
            ..CopyFixture::default()
        };
        assert_eq!(
            copy_auxiliaries(&mut catalog),
            Err(CopyAuxiliaryError::MissingIndex)
        );
        assert_eq!(
            catalog.calls,
            [
                Reserve(6),
                Read(0),
                Read(1),
                Copy(1),
                Append(Shared),
                Read(2)
            ]
        );
    }

    #[test]
    fn global_layout_depends_on_either_partition_definition() {
        use GlobalIndexFamily::*;
        use IndexLayout::*;
        for (table_partitioned, index_partitioned, ordinary, fulltext) in [
            (false, false, BuildLocalStorage, BuildLocalStorage),
            (false, true, UseResolvedColumns, Build),
            (true, false, UseResolvedColumns, Build),
            (true, true, UseResolvedColumns, Build),
        ] {
            let layout = |family| {
                IndexFacts {
                    family,
                    table_partitioned,
                    index_partitioned,
                }
                .layout()
            };
            assert_eq!(layout(Ordinary), ordinary);
            assert_eq!(layout(FullText), fulltext);
            assert_eq!(layout(Other), Build);
        }
    }

    #[derive(Debug, Eq, PartialEq)]
    enum Call {
        Reserve(usize),
        Index(usize),
        Lob(LobBuild),
    }

    #[derive(Default)]
    struct Fixture {
        has_columns: bool,
        has_auxiliary: bool,
        index_adds_lob: bool,
        fail_index: bool,
        calls: Vec<Call>,
    }

    impl Catalog for Fixture {
        type Error = &'static str;

        fn lob_facts(&self) -> Result<LobFacts, Self::Error> {
            Ok(LobFacts {
                has_columns: self.has_columns,
                has_auxiliary: self.has_auxiliary,
            })
        }

        fn reserve_ids(&mut self, count: usize) -> Result<(), Self::Error> {
            self.calls.push(Call::Reserve(count));
            Ok(())
        }

        fn index_facts(&self, _: usize) -> IndexFacts {
            IndexFacts {
                family: GlobalIndexFamily::Other,
                table_partitioned: false,
                index_partitioned: false,
            }
        }

        fn build_index(&mut self, slot: usize, _: IndexLayout) -> Result<(), Self::Error> {
            self.calls.push(Call::Index(slot));
            if self.fail_index {
                return Err("index");
            }
            self.has_columns |= self.index_adds_lob;
            Ok(())
        }

        fn build_lob(&mut self, build: LobBuild) -> Result<(), Self::Error> {
            self.calls.push(Call::Lob(build));
            self.has_auxiliary = true;
            Ok(())
        }
    }

    #[test]
    fn lob_ids_are_reserved_at_the_point_the_columns_are_known() {
        use Call::*;
        let mut fixture = Fixture {
            has_columns: true,
            ..Fixture::default()
        };
        assert_eq!(generate(&mut fixture, 2), Ok(()));
        assert_eq!(
            fixture.calls,
            [Reserve(4), Index(0), Index(1), Lob(LobBuild::Declared)]
        );

        let mut fixture = Fixture {
            index_adds_lob: true,
            ..Fixture::default()
        };
        assert_eq!(generate(&mut fixture, 1), Ok(()));
        assert_eq!(
            fixture.calls,
            [Reserve(1), Index(0), Reserve(2), Lob(LobBuild::Discovered)]
        );

        let mut fixture = Fixture {
            has_columns: true,
            fail_index: true,
            ..Fixture::default()
        };
        assert_eq!(generate(&mut fixture, 2), Err("index"));
        assert_eq!(fixture.calls, [Reserve(4), Index(0)]);
    }
}
