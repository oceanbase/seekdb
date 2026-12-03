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

pub(crate) struct Reference {
    pub system_function: bool,
    pub qualified: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum Lookup {
    Table,
    Resolved,
}

pub(crate) struct Dependency {
    pub hidden: bool,
    pub generated: bool,
    pub auto_increment: bool,
    pub has_column_group: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ReferenceError<E> {
    Engine(E),
    InvalidReference(usize),
    QualifiedColumn(usize),
    MissingColumn(usize),
    GeneratedDependency,
    AutoIncrementDependency,
}

pub(crate) trait DependencyBinder {
    type Error;

    fn reference(&self, slot: usize) -> Reference;
    fn lookup(&mut self, slot: usize, source: Lookup) -> Option<Dependency>;
    fn bind_column(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn add_column_group(&mut self) -> Result<(), Self::Error>;
    fn mark_source_column(&mut self);
}

pub(crate) fn bind_dependencies<B: DependencyBinder>(
    binder: &mut B,
    references: usize,
) -> Result<(), ReferenceError<B::Error>> {
    use ReferenceError::*;

    for slot in 0..references {
        let reference = binder.reference(slot);
        if reference.system_function {
            return Err(InvalidReference(slot));
        }
        if reference.qualified {
            return Err(QualifiedColumn(slot));
        }
        let dependency = binder.lookup(slot, Lookup::Table)
            .or_else(|| binder.lookup(slot, Lookup::Resolved))
            .filter(|column| !column.hidden)
            .ok_or(MissingColumn(slot))?;
        if dependency.generated {
            return Err(GeneratedDependency);
        }
        if dependency.auto_increment {
            return Err(AutoIncrementDependency);
        }

        binder.bind_column(slot).map_err(Engine)?;
        let group = if dependency.has_column_group {
            binder.add_column_group()
        } else {
            Ok(())
        };
        // A group write failure still leaves the bound source marked as a dependency.
        binder.mark_source_column();
        group.map_err(Engine)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Binder {
        table_hidden: bool,
        table_miss: bool,
        bad_group: bool,
        events: Vec<&'static str>,
    }

    impl DependencyBinder for Binder {
        type Error = &'static str;

        fn reference(&self, _: usize) -> Reference {
            Reference { system_function: false, qualified: false }
        }

        fn lookup(&mut self, _: usize, source: Lookup) -> Option<Dependency> {
            match source {
                Lookup::Table => {
                    self.events.push("table");
                    if self.table_miss {
                        return None;
                    }
                }
                Lookup::Resolved => self.events.push("resolved"),
            }
            Some(Dependency {
                hidden: self.table_hidden,
                generated: false,
                auto_increment: false,
                has_column_group: true,
            })
        }

        fn bind_column(&mut self, _: usize) -> Result<(), Self::Error> {
            self.events.push("bind");
            Ok(())
        }

        fn add_column_group(&mut self) -> Result<(), Self::Error> {
            self.events.push("group");
            if self.bad_group { Err("group") } else { Ok(()) }
        }

        fn mark_source_column(&mut self) {
            self.events.push("mark");
        }
    }

    #[test]
    fn dependencies_fall_back_only_on_miss_and_mark_a_bound_source_on_group_error() {
        let mut hidden = Binder { table_hidden: true, ..Binder::default() };
        assert_eq!(bind_dependencies(&mut hidden, 1), Err(ReferenceError::MissingColumn(0)));
        assert_eq!(hidden.events, ["table"]);

        let mut group_error = Binder { table_miss: true, bad_group: true, ..Binder::default() };
        assert_eq!(bind_dependencies(&mut group_error, 2), Err(ReferenceError::Engine("group")));
        assert_eq!(group_error.events, ["table", "resolved", "bind", "group", "mark"]);
    }
}
