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
#[derive(Clone, Copy, PartialEq, Eq)]
enum Table {
    Composite,
    Indexed,
    Mixed,
}
impl Table {
    fn schema(self) -> Arc<Schema> {
        let (kinds, nullable, primary, indexes) = match self {
            Self::Composite => (vec![I, I, I], vec![], vec![0, 1], vec![2]),
            Self::Indexed => (vec![I; 6], vec![0, 1], vec![2], vec![3]),
            Self::Mixed => (
                vec![I, Kind::Text, Kind::Blob, I],
                vec![1, 2, 3],
                vec![0],
                vec![],
            ),
        };
        Arc::new(Schema {
            namespace_id: self as u8,
            kinds,
            nullable,
            primary,
            indexes,
        })
    }
}

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
static NEXT: AtomicU64 = AtomicU64::new(0);
struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        let path = std::env::temp_dir().join(format!(
            "local-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
    }
}
fn record(table: Table, id: i64) -> Vec<Cell> {
    let mut row: Vec<_> = table
        .schema()
        .kinds
        .iter()
        .map(|&kind| match kind {
            Kind::Integer => Cell::Integer(0),
            Kind::Text => Cell::Text(vec![]),
            Kind::Blob => Cell::Blob(vec![]),
            _ => unreachable!(),
        })
        .collect();
    row[table.schema().primary[0]] = Cell::Integer(id);
    row
}
fn insert(table: Table, row: Vec<Cell>, upsert: bool) -> Mutation {
    Mutation {
        action: if upsert {
            Action::Upsert
        } else {
            Action::Insert
        },
        query: Query::all(table.schema()),
        assignments: row
            .into_iter()
            .enumerate()
            .map(|(column, value)| Assignment {
                column,
                value,
                clamp_column: None,
            })
            .collect(),
    }
}
fn all(store: &kv::Store, query: Query) -> Vec<Vec<Cell>> {
    let mut cursor = RowCursor::new(store, query).unwrap();
    let mut rows = vec![];
    while let Some(row) = cursor.next_row().unwrap() {
        rows.push(row);
    }
    rows
}
fn predicate(column: usize, compare: Compare, value: i64) -> Predicate {
    Predicate {
        column,
        compare,
        values: vec![Cell::Integer(value)],
    }
}
#[test]
fn rows_persist_with_binary_fields_and_preserve_other_namespaces() {
    let directory = Directory::new();
    let store = kv::Store::open(&directory.0).unwrap();
    let mut tx = store.begin().unwrap();
    tx.put(b"other/key", b"value").unwrap();
    for table in [Table::Composite, Table::Indexed, Table::Mixed] {
        let mut row = record(table, 12);
        if table == Table::Mixed {
            row[2] = Cell::Blob(vec![0, 1, 255, 0, 2]);
            row[1] = Cell::Text(b"text'\0value".to_vec());
        }
        insert(table, row, false).execute(&mut tx).unwrap();
    }
    tx.commit().unwrap();
    drop(store);
    let store = kv::Store::open(&directory.0).unwrap();
    for table in [Table::Composite, Table::Indexed, Table::Mixed] {
        let rows = all(&store, Query::all(table.schema()));
        assert_eq!(rows.len(), 1);
        if table == Table::Mixed {
            assert_eq!(rows[0][2], Cell::Blob(vec![0, 1, 255, 0, 2]));
        }
    }
    assert_eq!(store.get(b"other/key").unwrap().unwrap(), b"value");
}
#[test]
fn cross_table_transaction_rolls_back_on_duplicate_and_preserves_primary_identity() {
    let directory = Directory::new();
    let store = kv::Store::open(&directory.0).unwrap();
    let mut tx = store.begin().unwrap();
    insert(Table::Composite, record(Table::Composite, 9), false)
        .execute(&mut tx)
        .unwrap();
    tx.commit().unwrap();
    let mut tx = store.begin().unwrap();
    insert(Table::Indexed, record(Table::Indexed, 22), true)
        .execute(&mut tx)
        .unwrap();
    insert(Table::Mixed, record(Table::Mixed, 22), true)
        .execute(&mut tx)
        .unwrap();
    let mut duplicate = record(Table::Composite, 9);
    duplicate[2] = Cell::Integer(77);
    assert!(matches!(
        insert(Table::Composite, duplicate, false).execute(&mut tx),
        Err(Error::Duplicate)
    ));
    tx.rollback();
    assert!(all(&store, Query::all(Table::Indexed.schema())).is_empty());
    assert!(all(&store, Query::all(Table::Mixed.schema())).is_empty());
    let errors = all(&store, Query::all(Table::Composite.schema()));
    assert_eq!(errors[0][2], Cell::Integer(0));
}
#[test]
fn cleanup_uses_time_order_and_upserts_remove_old_index_keys() {
    let directory = Directory::new();
    let store = kv::Store::open(&directory.0).unwrap();
    let mut tx = store.begin().unwrap();
    for (id, time) in [(1, 300), (2, 100), (3, 200)] {
        let mut row = record(Table::Composite, id);
        row[2] = Cell::Integer(time);
        insert(Table::Composite, row, false)
            .execute(&mut tx)
            .unwrap();
    }
    tx.commit().unwrap();
    let mut query = Query::all(Table::Composite.schema());
    query.order = Some(2);
    query.limit = Some(1);
    query.predicates.push(predicate(2, Compare::Less, 250));
    let mut tx = store.begin().unwrap();
    assert_eq!(
        Mutation {
            action: Action::Delete,
            query,
            assignments: vec![]
        }
        .execute(&mut tx)
        .unwrap(),
        1
    );
    let mut updated = record(Table::Composite, 3);
    updated[2] = Cell::Integer(400);
    insert(Table::Composite, updated, true)
        .execute(&mut tx)
        .unwrap();
    tx.commit().unwrap();
    let mut query = Query::all(Table::Composite.schema());
    query.order = Some(2);
    let rows = all(&store, query);
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0][0], Cell::Integer(1));
    assert_eq!(rows[1][0], Cell::Integer(3));
}
#[test]
fn long_cursor_keeps_its_view_while_other_tables_are_modified() {
    let directory = Directory::new();
    let store = kv::Store::open(&directory.0).unwrap();
    let mut tx = store.begin().unwrap();
    for id in 0..5 {
        insert(Table::Indexed, record(Table::Indexed, id), true)
            .execute(&mut tx)
            .unwrap();
    }
    tx.commit().unwrap();
    let mut cursor = RowCursor::new(&store, Query::all(Table::Indexed.schema())).unwrap();
    assert_eq!(cursor.next_row().unwrap().unwrap()[2], Cell::Integer(0));
    let mut tx = store.begin().unwrap();
    Mutation {
        action: Action::Delete,
        query: Query::all(Table::Indexed.schema()),
        assignments: vec![],
    }
    .execute(&mut tx)
    .unwrap();
    insert(Table::Indexed, record(Table::Indexed, 99), true)
        .execute(&mut tx)
        .unwrap();
    tx.commit().unwrap();
    for id in 1..5 {
        assert_eq!(cursor.next_row().unwrap().unwrap()[2], Cell::Integer(id));
    }
    assert!(cursor.next_row().unwrap().is_none());
    assert_eq!(all(&store, Query::all(Table::Indexed.schema())).len(), 1);
}
#[test]
fn conditional_updates_count_affected_rows_and_clamp_to_another_column() {
    let directory = Directory::new();
    let store = kv::Store::open(&directory.0).unwrap();
    let mut tx = store.begin().unwrap();
    for (id, bound, status) in [(1, 50, 0), (2, 80, 1), (3, 120, 0)] {
        let mut row = record(Table::Indexed, id);
        row[3] = Cell::Integer(bound);
        row[5] = Cell::Integer(status);
        insert(Table::Indexed, row, true).execute(&mut tx).unwrap();
    }
    tx.commit().unwrap();
    let mut query = Query::all(Table::Indexed.schema());
    query.predicates = vec![
        predicate(3, Compare::GreaterEqual, 60),
        predicate(4, Compare::Less, 100),
        predicate(5, Compare::NotEqual, 1),
    ];
    let mut tx = store.begin().unwrap();
    assert_eq!(
        Mutation {
            action: Action::Update,
            query,
            assignments: vec![Assignment {
                column: 4,
                value: Cell::Integer(100),
                clamp_column: Some(3)
            }]
        }
        .execute(&mut tx)
        .unwrap(),
        1
    );
    tx.commit().unwrap();
    let rows = all(&store, Query::all(Table::Indexed.schema()));
    assert_eq!(
        rows.iter().map(|r| r[4].clone()).collect::<Vec<_>>(),
        vec![Cell::Integer(0), Cell::Integer(0), Cell::Integer(100)]
    );
    let mut query = Query::all(Table::Indexed.schema());
    query.order = Some(3);
    query.columns = vec![3];
    query.limit = Some(1);
    assert_eq!(all(&store, query), vec![vec![Cell::Integer(50)]]);
}
#[test]
fn aggregates_and_paginated_queries_preserve_empty_and_null_semantics() {
    let directory = Directory::new();
    let store = kv::Store::open(&directory.0).unwrap();
    let mut query = Query::all(Table::Mixed.schema());
    query.columns = vec![0];
    query.aggregate = Aggregate::Max;
    assert_eq!(all(&store, query.clone()), vec![vec![Cell::Null]]);
    let mut tx = store.begin().unwrap();
    for id in [9, -3, 0, 2] {
        insert(Table::Mixed, record(Table::Mixed, id), false)
            .execute(&mut tx)
            .unwrap();
    }
    tx.commit().unwrap();
    assert_eq!(all(&store, query), vec![vec![Cell::Integer(9)]]);
    let mut query = Query::all(Table::Mixed.schema());
    query.columns = vec![0];
    query.order = Some(0);
    query.offset = 1;
    query.limit = Some(2);
    assert_eq!(
        all(&store, query),
        vec![vec![Cell::Integer(0)], vec![Cell::Integer(2)]]
    );
    let mut query = Query::all(Table::Mixed.schema());
    query.aggregate = Aggregate::Count;
    query.predicates = vec![predicate(0, Compare::Greater, 100)];
    assert_eq!(all(&store, query), vec![vec![Cell::Integer(0)]]);
}
#[test]
fn primary_ranges_and_in_lists_handle_signed_boundaries_without_duplicates() {
    let directory = Directory::new();
    let store = kv::Store::open(&directory.0).unwrap();
    let mut tx = store.begin().unwrap();
    for id in [i64::MIN, -3, 0, 2, 9, i64::MAX] {
        insert(Table::Mixed, record(Table::Mixed, id), false)
            .execute(&mut tx)
            .unwrap();
    }
    tx.commit().unwrap();
    let mut query = Query::all(Table::Mixed.schema());
    query.columns = vec![0];
    query.predicates = vec![
        predicate(0, Compare::Greater, -3),
        predicate(0, Compare::LessEqual, 9),
    ];
    assert_eq!(
        all(&store, query),
        vec![
            vec![Cell::Integer(0)],
            vec![Cell::Integer(2)],
            vec![Cell::Integer(9)]
        ]
    );
    let mut query = Query::all(Table::Mixed.schema());
    query.columns = vec![0];
    query.predicates = vec![predicate(0, Compare::Greater, i64::MAX)];
    assert!(all(&store, query).is_empty());
    let mut query = Query::all(Table::Mixed.schema());
    query.columns = vec![0];
    query.predicates = vec![Predicate {
        column: 0,
        compare: Compare::In,
        values: vec![
            Cell::Integer(9),
            Cell::Integer(-3),
            Cell::Integer(9),
            Cell::Integer(5),
        ],
    }];
    assert_eq!(
        all(&store, query.clone()),
        vec![vec![Cell::Integer(-3)], vec![Cell::Integer(9)]]
    );
    let mut tx = store.begin().unwrap();
    assert_eq!(
        Mutation {
            action: Action::Delete,
            query,
            assignments: vec![]
        }
        .execute(&mut tx)
        .unwrap(),
        2
    );
    tx.commit().unwrap();
    assert_eq!(all(&store, Query::all(Table::Mixed.schema())).len(), 4);
}
#[test]
fn transaction_reads_its_writes_and_can_compute_a_following_update() {
    let directory = Directory::new();
    let store = kv::Store::open(&directory.0).unwrap();
    let mut tx = store.begin().unwrap();
    insert(Table::Mixed, record(Table::Mixed, 22), false)
        .execute(&mut tx)
        .unwrap();
    let mut query = Query::all(Table::Mixed.schema());
    query.columns = vec![3];
    query.predicates = vec![predicate(0, Compare::Equal, 22)];
    let mut old = None;
    query
        .visit_transaction(&tx, |row| {
            old = Some(row[0].clone());
            true
        })
        .unwrap();
    assert_eq!(old, Some(Cell::Integer(0)));
    Mutation {
        action: Action::Update,
        query: query.clone(),
        assignments: vec![Assignment {
            column: 3,
            value: Cell::Integer(73),
            clamp_column: None,
        }],
    }
    .execute(&mut tx)
    .unwrap();
    query
        .visit_transaction(&tx, |row| {
            assert_eq!(row[0], Cell::Integer(73));
            true
        })
        .unwrap();
    tx.rollback();
    assert!(all(&store, Query::all(Table::Mixed.schema())).is_empty());
}
#[test]
fn large_payload_batch_fits_the_transaction_budget() {
    let directory = Directory::new();
    let store = kv::Store::open_with_options(
        &directory.0,
        kv::Options {
            max_transaction_pages: 16384,
        },
        file_io::DirectoryDurability::Required,
        &mut file_io::DirectorySyncSummary::default(),
    )
    .unwrap();
    let mut tx = store.begin().unwrap();
    for id in 1..=128 {
        insert(Table::Indexed, record(Table::Indexed, id), true)
            .execute(&mut tx)
            .unwrap();
        let mut row = record(Table::Mixed, id);
        row[1] = Cell::Text(vec![b'x'; 84 * 1024]);
        row[2] = Cell::Blob(vec![37; 32 * 1024]);
        insert(Table::Mixed, row, true).execute(&mut tx).unwrap();
    }
    let commit = tx.commit().unwrap();
    assert!(commit.pages_written < 16384);
    assert_eq!(all(&store, Query::all(Table::Indexed.schema())).len(), 128);
    assert_eq!(all(&store, Query::all(Table::Mixed.schema())).len(), 128);
}

#[test]
fn exhausted_cursors_release_their_snapshots() {
    let directory = Directory::new();
    let store = kv::Store::open(&directory.0).unwrap();
    let schema = Table::Mixed.schema();
    let mut query = Query::all(Arc::clone(&schema));
    query.columns = vec![0];

    let mut tx = store.begin().unwrap();
    insert(Table::Mixed, record(Table::Mixed, 7), false)
        .execute(&mut tx).unwrap();
    tx.commit().unwrap();
    let mut cursors: Vec<_> = (0..65)
        .map(|_| RowCursor::new(&store, query.clone()).unwrap())
        .collect();
    let mut tx = store.begin().unwrap();
    insert(Table::Mixed, record(Table::Mixed, 8), false)
        .execute(&mut tx).unwrap();
    tx.commit().unwrap();

    for cursor in &mut cursors {
        assert_eq!(cursor.next_row().unwrap(), Some(vec![Cell::Integer(7)]));
        assert_eq!(cursor.next_row().unwrap(), None);
    }
    drop(store);
    let reopened = kv::Store::open(&directory.0).unwrap();
    assert_eq!(all(&reopened, Query::all(schema)).len(), 2);
    assert_eq!(cursors[0].next_row().unwrap(), None);
}

#[test]
fn checkpoint_staging_keeps_previous_head_visible() {
    use crate::checkpoint::{self, Publication};

    let directory = Directory::new();
    let store = kv::Store::open(&directory.0).unwrap();
    let schema = Schema {
        namespace_id: 11,
        kinds: vec![I, I, Kind::Blob],
        nullable: vec![],
        primary: vec![0],
        indexes: vec![],
    };
    let read = || {
        let mut image = Vec::new();
        checkpoint::read(&store, &schema, |chunk| image.extend_from_slice(chunk)).unwrap();
        image
    };

    assert!(matches!(
        checkpoint::publish(&store, &schema, 1, b"old", false, || assert!(read().is_empty())).unwrap(),
        Publication::Published { cleanup: Ok(()) }
    ));
    let new = vec![0xab; 9 * 1024 * 1024 + 17];
    assert!(matches!(
        checkpoint::publish(&store, &schema, 2, &new, false, || assert_eq!(read(), b"old")).unwrap(),
        Publication::Published { cleanup: Ok(()) }
    ));
    assert_eq!(read(), new);
    assert!(matches!(
        checkpoint::publish(&store, &schema, 1, b"stale", true, || unreachable!()).unwrap(),
        Publication::Superseded
    ));
    assert!(matches!(
        checkpoint::publish(&store, &schema, 2, &new, true, || unreachable!()).unwrap(),
        Publication::Published { cleanup: Ok(()) }
    ));
    assert!(matches!(
        checkpoint::publish(&store, &schema, 2, b"replacement", true, || assert_eq!(read(), new)).unwrap(),
        Publication::Published { cleanup: Ok(()) }
    ));
    assert_eq!(read(), b"replacement");
    drop(store);

    let reopened = kv::Store::open(&directory.0).unwrap();
    let mut image = Vec::new();
    checkpoint::read(&reopened, &schema, |chunk| image.extend_from_slice(chunk)).unwrap();
    assert_eq!(image, b"replacement");
}

#[test]
fn tablet_roots_recover_from_one_snapshot_during_replacement_and_removal() {
    use crate::tablet_root::{self, Kind as RootKind, Owner};

    let directory = Directory::new();
    let store = kv::Store::open(&directory.0).unwrap();
    let schema = Schema {
        namespace_id: 8,
        kinds: vec![I, I, Kind::Blob],
        nullable: vec![],
        primary: vec![0],
        indexes: vec![],
    };
    assert!(matches!(
        tablet_root::publish(&store, &schema, 1, RootKind::Descriptor, Some(Owner::Legacy), b"descriptor"),
        Err(crate::records::Error::Invalid)
    ));
    tablet_root::publish(&store, &schema, 1, RootKind::Descriptor, Some(Owner::Rust), b"descriptor").unwrap();
    tablet_root::publish(&store, &schema, 2, RootKind::EmptyShell, None, b"empty shell").unwrap();

    let mut recovered = Vec::new();
    tablet_root::visit(&store, &schema, |root| {
        if root.id == 1 {
            tablet_root::publish(&store, &schema, 1, RootKind::EmptyShell, None, b"new shell").unwrap();
            tablet_root::remove(&store, &schema, 2).unwrap();
        }
        recovered.push((root.id, root.kind, root.owner, root.bytes));
        true
    }).unwrap();
    assert_eq!(recovered, [
        (1, RootKind::Descriptor, Owner::Rust, b"descriptor".to_vec()),
        (2, RootKind::EmptyShell, Owner::Legacy, b"empty shell".to_vec()),
    ]);
    drop(store);

    let reopened = kv::Store::open(&directory.0).unwrap();
    tablet_root::publish(&reopened, &schema, 1, RootKind::Block, Some(Owner::Rust), b"block address").unwrap();
    assert!(matches!(
        tablet_root::publish(&reopened, &schema, 1, RootKind::Block, Some(Owner::Legacy), b"wrong owner"),
        Err(crate::records::Error::Duplicate)
    ));
    let root = tablet_root::get(&reopened, &schema, 1).unwrap().unwrap();
    assert_eq!(root.kind, RootKind::EmptyShell);
    assert_eq!(root.owner, Owner::Rust);
    assert_eq!(root.bytes, b"new shell");
    assert!(tablet_root::get(&reopened, &schema, 2).unwrap().is_none());
    tablet_root::remove(&reopened, &schema, 2).unwrap();
}
