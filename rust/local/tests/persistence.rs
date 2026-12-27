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

use kv::KVStore;
use local::records::{
    Action, Assignment,
    Cell::{self, Blob, Integer, Null},
    Error, Kind, Mutation, Query, RowCursor, Schema,
};
use std::sync::Arc;
use tempfile::tempdir;

#[test]
fn reopen_preserves_committed_rows_and_expiry_order_after_rollback() {
    let dir = tempdir().unwrap();
    assert!(KVStore::open_existing(dir.path()).is_err());
    let store = KVStore::open(dir.path()).unwrap();
    let table = Arc::new(
        Schema::new(
            1,
            vec![Kind::Integer, Kind::Integer, Kind::Blob],
            vec![2],
            vec![0],
            vec![1],
        )
        .unwrap(),
    );
    let write = |action, row: &[Cell]| Mutation {
        action,
        query: Query::all(table.clone()),
        assignments: row
            .iter()
            .cloned()
            .enumerate()
            .map(|(column, value)| Assignment {
                column,
                value,
                clamp_column: None,
            })
            .collect(),
    };

    let first = vec![Integer(1), Integer(30), Blob(vec![0, 255, 0])];
    let second = vec![Integer(2), Integer(20), Null];
    let mut tx = store.begin().unwrap();
    write(Action::Insert, &[Integer(1), Integer(10), Null])
        .execute(&mut tx)
        .unwrap();
    write(Action::Insert, &second).execute(&mut tx).unwrap();
    tx.commit().unwrap();

    let mut tx = store.begin().unwrap();
    write(Action::Upsert, &first).execute(&mut tx).unwrap();
    tx.commit().unwrap();

    let mut tx = store.begin().unwrap();
    write(Action::Upsert, &[Integer(2), Integer(40), Null])
        .execute(&mut tx)
        .unwrap();
    assert!(matches!(
        write(Action::Insert, &first).execute(&mut tx),
        Err(Error::Duplicate)
    ));
    tx.rollback();
    drop(store);

    let store = KVStore::open_existing(dir.path()).unwrap();
    for (order, rows) in [(None, [&first, &second]), (Some(1), [&second, &first])] {
        let mut query = Query::all(table.clone());
        query.order = order;
        let mut cursor = RowCursor::new(&store, query).unwrap();
        for row in rows {
            assert_eq!(cursor.next_row().unwrap().as_ref(), Some(row));
        }
        assert_eq!(cursor.next_row().unwrap(), None);
    }
}
