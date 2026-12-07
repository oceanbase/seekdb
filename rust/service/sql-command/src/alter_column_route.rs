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

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Operation {
    Add,
    Move,
    Other,
}

pub(crate) struct Placement {
    pub operation: Operation,
    pub first: bool,
    pub before: bool,
    pub after: bool,
    pub before_is_source: bool,
    pub after_is_source: bool,
}

pub(crate) struct Column {
    pub hidden: bool,
    pub source: bool,
    pub before: bool,
    pub after: bool,
}

pub(crate) trait ColumnOrder {
    type Error;

    fn next_column(&mut self) -> Result<Option<Column>, Self::Error>;
    fn after_is_tail(&self) -> bool;
}

pub(crate) struct Route {
    pub heap: bool,
    pub heap_primary_key_column: bool,
    pub declare_primary_key: bool,
    pub has_no_primary_key: bool,
    pub nullable: bool,
    pub rowkey: bool,
    pub old_length: i32,
    pub new_length: i32,
}

pub(crate) trait Catalog {
    type Error;

    fn changes_order(&mut self) -> Result<bool, Error<Self::Error>>;
    fn schema_rewrites(&mut self) -> Result<bool, Self::Error>;
    fn has_vector_index(&self) -> Result<bool, Self::Error>;
    fn vector_indexes(&mut self) -> Result<usize, Self::Error>;
    fn load_vector_index(&mut self, slot: usize) -> Result<bool, Self::Error>;
    fn vector_extra_size(&self) -> Result<i64, Self::Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error<E> {
    Catalog(E),
    InvalidPlacement,
    HeapPrimaryKey,
}

pub(crate) fn changes_order<C: ColumnOrder>(
    catalog: &mut C,
    placement: &Placement,
    changed: &mut bool,
) -> Result<(), Error<C::Error>> {
    let positions =
        u8::from(placement.first) + u8::from(placement.before) + u8::from(placement.after);
    if positions > 1 {
        return Err(Error::InvalidPlacement);
    }
    *changed = positions == 1;
    if !*changed {
        return Ok(());
    }

    match placement.operation {
        Operation::Add => {
            *changed = !(placement.after && catalog.after_is_tail());
        }
        Operation::Move => {
            if !placement.first {
                loop {
                    let Some(column) = catalog.next_column().map_err(Error::Catalog)? else {
                        return Ok(());
                    };
                    let matches_left = if placement.before {
                        column.source
                    } else {
                        column.after
                    };
                    if matches_left {
                        let same_name = if placement.before {
                            placement.before_is_source
                        } else {
                            placement.after_is_source
                        };
                        if same_name {
                            *changed = false;
                            return Ok(());
                        }
                        break;
                    }
                }
            }

            while let Some(column) = catalog.next_column().map_err(Error::Catalog)? {
                if !column.hidden {
                    *changed = !(if placement.before {
                        column.before
                    } else {
                        column.source
                    });
                    break;
                }
            }
        }
        Operation::Other => {}
    }
    Ok(())
}

pub(crate) fn select<C: Catalog>(
    catalog: &mut C,
    route: &Route,
    offline: &mut bool,
) -> Result<(), Error<C::Error>> {
    let changes_order = catalog.changes_order()?;
    let rewrites = catalog.schema_rewrites().map_err(Error::Catalog)?;
    *offline = changes_order || rewrites || (route.has_no_primary_key && route.declare_primary_key);
    if route.heap
        && (route.declare_primary_key
            || (route.heap_primary_key_column && (rewrites || route.nullable)))
    {
        return Err(Error::HeapPrimaryKey);
    }
    if *offline || !catalog.has_vector_index().map_err(Error::Catalog)? {
        return Ok(());
    }
    if route.rowkey && route.old_length != route.new_length {
        for slot in 0..catalog.vector_indexes().map_err(Error::Catalog)? {
            if catalog.load_vector_index(slot).map_err(Error::Catalog)?
                && catalog.vector_extra_size().map_err(Error::Catalog)? > 0
            {
                *offline = true;
                break;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[derive(Default)]
    struct Order {
        columns: VecDeque<Result<Column, &'static str>>,
        tail: bool,
    }

    impl ColumnOrder for Order {
        type Error = &'static str;

        fn next_column(&mut self) -> Result<Option<Column>, Self::Error> {
            self.columns.pop_front().transpose()
        }

        fn after_is_tail(&self) -> bool {
            self.tail
        }
    }

    fn position() -> Placement {
        Placement {
            operation: Operation::Move,
            first: false,
            before: false,
            after: true,
            before_is_source: false,
            after_is_source: false,
        }
    }

    fn column(
        hidden: bool,
        source: bool,
        before: bool,
        after: bool,
    ) -> Result<Column, &'static str> {
        Ok(Column {
            hidden,
            source,
            before,
            after,
        })
    }

    #[test]
    fn hidden_columns_around_anchors_do_not_make_a_move() {
        let mut placement = position();
        let mut order = Order {
            columns: [
                column(false, false, false, true),
                column(true, false, false, false),
                column(false, true, false, false),
                Err("unreadable suffix"),
            ]
            .into(),
            tail: false,
        };
        let mut changed = true;
        assert_eq!(changes_order(&mut order, &placement, &mut changed), Ok(()));
        assert!(!changed);
        assert_eq!(order.columns.len(), 1);

        placement.before = true;
        placement.after = false;
        order.columns = [
            column(false, true, false, false),
            column(true, false, false, false),
            column(false, false, true, false),
        ]
        .into();
        assert_eq!(changes_order(&mut order, &placement, &mut changed), Ok(()));
        assert!(!changed);
    }

    #[test]
    fn same_name_shortcut_and_iterator_errors_preserve_placement_state() {
        let mut placement = position();
        placement.after_is_source = true;
        let mut order = Order {
            columns: [column(false, true, false, true), Err("unreadable suffix")].into(),
            tail: false,
        };
        let mut changed = true;
        assert_eq!(changes_order(&mut order, &placement, &mut changed), Ok(()));
        assert!(!changed);
        assert_eq!(order.columns.len(), 1);

        placement.first = true;
        assert_eq!(
            changes_order(&mut order, &placement, &mut changed),
            Err(Error::InvalidPlacement)
        );
        assert!(!changed);
        placement.after = false;
        assert_eq!(
            changes_order(&mut order, &placement, &mut changed),
            Err(Error::Catalog("unreadable suffix"))
        );
        assert!(changed);

        assert_eq!(changes_order(&mut order, &placement, &mut changed), Ok(()));
        assert!(changed);
    }

    #[test]
    fn add_after_the_last_column_preserves_current_order() {
        let mut placement = position();
        placement.operation = Operation::Add;
        let mut order = Order {
            tail: true,
            ..Order::default()
        };
        let mut changed = true;
        assert_eq!(changes_order(&mut order, &placement, &mut changed), Ok(()));
        assert!(!changed);
        order.tail = false;
        assert_eq!(changes_order(&mut order, &placement, &mut changed), Ok(()));
        assert!(changed);
    }

    #[derive(Default)]
    struct TestCatalog {
        reads: Vec<&'static str>,
        vector: Vec<Option<i64>>,
        slot: usize,
        order: bool,
        rewrite: bool,
    }

    impl Catalog for TestCatalog {
        type Error = &'static str;

        fn changes_order(&mut self) -> Result<bool, Error<Self::Error>> {
            self.reads.push("order");
            Ok(self.order)
        }

        fn schema_rewrites(&mut self) -> Result<bool, Self::Error> {
            self.reads.push("schema");
            Ok(self.rewrite)
        }

        fn has_vector_index(&self) -> Result<bool, Self::Error> {
            Ok(!self.vector.is_empty())
        }

        fn vector_indexes(&mut self) -> Result<usize, Self::Error> {
            self.reads.push("vector indexes");
            Ok(self.vector.len())
        }

        fn load_vector_index(&mut self, slot: usize) -> Result<bool, Self::Error> {
            self.reads.push("index");
            self.slot = slot;
            Ok(self.vector[slot].is_some())
        }

        fn vector_extra_size(&self) -> Result<i64, Self::Error> {
            self.vector[self.slot].ok_or("not a delta buffer")
        }
    }

    fn route() -> Route {
        Route {
            heap: false,
            heap_primary_key_column: false,
            declare_primary_key: false,
            has_no_primary_key: false,
            nullable: false,
            rowkey: true,
            old_length: 10,
            new_length: 16,
        }
    }

    #[test]
    fn heap_restriction_and_reordering_skip_vector_reads() {
        let mut catalog = TestCatalog {
            vector: vec![Some(12)],
            rewrite: true,
            ..TestCatalog::default()
        };
        let mut route = route();
        route.heap = true;
        route.heap_primary_key_column = true;
        let mut offline = false;
        assert_eq!(
            select(&mut catalog, &route, &mut offline),
            Err(Error::HeapPrimaryKey)
        );
        assert!(offline);
        assert_eq!(catalog.reads, ["order", "schema"]);

        catalog.reads.clear();
        catalog.rewrite = false;
        catalog.order = true;
        assert_eq!(select(&mut catalog, &route, &mut offline), Ok(()));
        assert!(offline);
        assert_eq!(catalog.reads, ["order", "schema"]);
    }

    #[test]
    fn extra_storage_rewrites_length_changes_and_stops_the_scan() {
        let mut catalog = TestCatalog {
            vector: vec![None, Some(0), Some(12), Some(0)],
            ..TestCatalog::default()
        };
        let mut route = route();
        let mut offline = false;
        assert_eq!(select(&mut catalog, &route, &mut offline), Ok(()));
        assert!(offline);
        assert_eq!(
            catalog.reads,
            [
                "order",
                "schema",
                "vector indexes",
                "index",
                "index",
                "index"
            ]
        );

        catalog.reads.clear();
        route.new_length = route.old_length;
        assert_eq!(select(&mut catalog, &route, &mut offline), Ok(()));
        assert!(!offline);
        assert_eq!(catalog.reads, ["order", "schema"]);
    }
}
