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

pub(crate) struct DatabaseEntry {
    pub id: u64,
    pub recycle_bin: bool,
}

pub(crate) trait ActiveDatabase {
    type Error;

    fn lookup(&mut self) -> Result<Option<DatabaseEntry>, Self::Error>;
    fn recycled(&mut self, id: u64) -> Result<Option<bool>, Self::Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DatabaseError<E> {
    Service(E),
    Missing,
    Recycled,
}

pub(crate) fn active_database<C: ActiveDatabase>(catalog: &mut C) -> Result<u64, DatabaseError<C::Error>> {
    use DatabaseError::*;

    let database = catalog.lookup().map_err(Service)?.ok_or(Missing)?;
    if database.recycle_bin {
        return Err(Recycled);
    }
    match catalog.recycled(database.id).map_err(Service)? {
        Some(true) => Err(Recycled),
        Some(false) => Ok(database.id),
        None => Err(Missing),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Database {
        reserved: bool,
        state: Option<bool>,
        reads: usize,
    }

    impl ActiveDatabase for Database {
        type Error = ();

        fn lookup(&mut self) -> Result<Option<DatabaseEntry>, ()> {
            Ok(Some(DatabaseEntry { id: 9, recycle_bin: self.reserved }))
        }

        fn recycled(&mut self, id: u64) -> Result<Option<bool>, ()> {
            assert_eq!(id, 9);
            self.reads += 1;
            Ok(self.state)
        }
    }

    #[test]
    fn reserved_recycle_bin_is_rejected_before_reading_database_state() {
        let mut catalog = Database { reserved: true, state: None, reads: 0 };
        assert_eq!(active_database(&mut catalog), Err(DatabaseError::Recycled));
        assert_eq!(catalog.reads, 0);
        catalog.reserved = false;
        assert_eq!(active_database(&mut catalog), Err(DatabaseError::Missing));
        assert_eq!(catalog.reads, 1);
    }
}
