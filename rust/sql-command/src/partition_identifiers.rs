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
pub(crate) enum Level {
    Table,
    Partition,
    Subpartition,
    Invalid,
}

#[derive(Clone, Copy)]
pub(crate) struct Facts {
    pub level: Level,
    pub inner: bool,
    pub system: bool,
    pub virtual_or_view: bool,
    pub parents: i64,
    pub configured_parents: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Request {
    Objects { children_only: bool },
    Tablets,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Route {
    Skip,
    SchemaId,
    Table,
    Parents,
    Children,
    ParentsThenChildren,
    Invalid,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Plan {
    pub count: i64,
    pub route: Route,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error<E> {
    InvalidLayout,
    InvalidCount,
    Write(E),
}

pub(crate) fn plan(facts: Facts, request: Request, leaf_count: impl FnOnce() -> i64) -> Result<Plan, Error<()>> {
    let (count, route) = match request {
        Request::Objects { children_only } => {
            if facts.level == Level::Invalid {
                return Err(Error::InvalidLayout);
            }
            if facts.inner || facts.level == Level::Table {
                return Ok(Plan { count: 0, route: Route::Skip });
            }
            if facts.parents != facts.configured_parents {
                return Err(Error::InvalidLayout);
            }
            let leaves = leaf_count();
            if leaves <= 0 {
                return Err(Error::InvalidCount);
            }
            match (facts.level, children_only) {
                (Level::Subpartition, false) => (
                    leaves.checked_add(facts.configured_parents).ok_or(Error::InvalidLayout)?,
                    Route::ParentsThenChildren,
                ),
                (Level::Subpartition, true) => (leaves, Route::Children),
                (_, false) => (leaves, Route::Parents),
                (_, true) => (leaves, Route::Skip),
            }
        }
        Request::Tablets if facts.system => (0, Route::SchemaId),
        Request::Tablets if facts.virtual_or_view => (0, Route::Skip),
        Request::Tablets => {
            let leaves = leaf_count();
            if leaves <= 0 {
                return Err(Error::InvalidLayout);
            }
            (leaves, match facts.level {
                Level::Table => Route::Table,
                Level::Partition => Route::Parents,
                Level::Subpartition => Route::Children,
                Level::Invalid => Route::Invalid,
            })
        }
    };
    Ok(Plan { count, route })
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Target {
    SchemaId,
    Table,
    Parent(i64),
    Child { parent: i64, slot: i64 },
}

pub(crate) struct Children {
    pub count: i64,
    pub has_array: bool,
    pub parent_id: i64,
}

pub(crate) trait Writer {
    type Error;

    fn children(&self, parent: i64) -> Result<Children, Self::Error>;
    fn write(&mut self, target: Target) -> Result<(), Self::Error>;
}

pub(crate) fn apply<W: Writer>(
    writer: &mut W, route: Route, request: Request, parents: i64, has_parts: bool,
) -> Result<(), Error<W::Error>> {
    match route {
        Route::Skip => return Ok(()),
        Route::Invalid => return Err(Error::InvalidLayout),
        Route::SchemaId => return writer.write(Target::SchemaId).map_err(Error::Write),
        Route::Table => return writer.write(Target::Table).map_err(Error::Write),
        _ => (),
    }
    if !has_parts {
        return Err(Error::InvalidLayout);
    }
    if matches!(route, Route::Parents | Route::ParentsThenChildren) {
        for parent in 0..parents {
            writer.write(Target::Parent(parent)).map_err(Error::Write)?;
        }
    }
    if matches!(route, Route::Children | Route::ParentsThenChildren) {
        let require_object_id = matches!(request, Request::Objects { .. });
        for parent in 0..parents {
            let children = writer.children(parent).map_err(Error::Write)?;
            if !children.has_array || (require_object_id && (children.parent_id <= 0 || children.count <= 0)) {
                return Err(Error::InvalidLayout);
            }
            for slot in 0..children.count {
                writer.write(Target::Child { parent, slot }).map_err(Error::Write)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn composite_objects_reserve_parent_ids_only_when_new_parents_are_needed() {
        let facts = Facts {
            level: Level::Subpartition, inner: false, system: false, virtual_or_view: false,
            parents: 2, configured_parents: 2,
        };
        let all = Request::Objects { children_only: false };
        let children = Request::Objects { children_only: true };
        assert_eq!(plan(facts, all, || 5), Ok(Plan { count: 7, route: Route::ParentsThenChildren }));
        assert_eq!(plan(facts, children, || 5), Ok(Plan { count: 5, route: Route::Children }));
        assert_eq!(plan(facts, Request::Tablets, || 5), Ok(Plan { count: 5, route: Route::Children }));
        assert_eq!(
            plan(Facts { system: true, ..facts }, Request::Tablets, || panic!("no tablet reservation for system tables")),
            Ok(Plan { count: 0, route: Route::SchemaId }),
        );
    }

    #[test]
    fn object_ids_follow_parents_then_children_and_children_only_preserves_parent_ids() {
        struct Recording(Vec<Target>);
        impl Writer for Recording {
            type Error = ();

            fn children(&self, parent: i64) -> Result<Children, ()> {
                Ok(Children { count: parent + 1, has_array: true, parent_id: parent + 10 })
            }
            fn write(&mut self, target: Target) -> Result<(), ()> {
                self.0.push(target);
                Ok(())
            }
        }
        let request = Request::Objects { children_only: false };
        let mut writer = Recording(Vec::new());
        assert_eq!(apply(&mut writer, Route::ParentsThenChildren, request, 2, true), Ok(()));
        assert_eq!(writer.0, vec![
            Target::Parent(0),
            Target::Parent(1),
            Target::Child { parent: 0, slot: 0 },
            Target::Child { parent: 1, slot: 0 },
            Target::Child { parent: 1, slot: 1 },
        ]);
        let mut writer = Recording(Vec::new());
        assert_eq!(apply(&mut writer, Route::Children, Request::Objects { children_only: true }, 1, true), Ok(()));
        assert_eq!(writer.0, vec![Target::Child { parent: 0, slot: 0 }]);
    }
}
