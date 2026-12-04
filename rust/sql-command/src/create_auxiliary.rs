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

#[cfg(test)]
mod tests {
    use super::*;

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
