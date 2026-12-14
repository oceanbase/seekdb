// Copyright (c) 2025 OceanBase.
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

// The instance lock covers this marker. Leave it in place until all clients
// have drained so an interrupted recovery also retries the reset.
use crate::RowStore as Instance;
use native_catalog::TableName;
use std::{fs, io, path::Path};

const RUNNING: &str = ".server-running";

pub fn start(instance: &Instance) -> io::Result<()> {
    let path = Path::new(RUNNING);
    if path.try_exists()? {
        if !path.symlink_metadata()?.is_file() || path.metadata()?.len() != 0 {
            return Err(io::Error::other("invalid server state marker"));
        }
        reset(instance).map_err(|error| io::Error::other(format!("reset unlogged tables: {error:?}")))?;
    } else {
        fs::File::create_new(path)?.sync_all()?;
        fs::File::open(".")?.sync_all()?;
    }
    Ok(())
}

pub fn clean_shutdown() -> io::Result<()> {
    fs::remove_file(RUNNING)?;
    fs::File::open(".")?.sync_all()
}

fn reset(instance: &Instance) -> Result<(), native_catalog::Error> {
    let snapshot = instance
        .engine()
        .snapshot(None)
        .map_err(native_catalog::Error::Transaction)?;
    for database in instance.list_databases(&snapshot)? {
        for entry in instance.list_tables(&snapshot, &database)? {
            let parsed = parser::parse(
                &entry.table.definition,
                parser::SqlMode::postgres(),
                parser::ParseMode::Sql,
                parser::StackBounds {
                    low: 0,
                    high: usize::MAX,
                },
            )
            .map_err(|_| native_catalog::Error::InvalidCatalog)?;
            if parsed.root().create_table().is_some_and(|create| create.unlogged) {
                instance.truncate_table(TableName {
                    database: &database,
                    table: &entry.name,
                })?;
            }
        }
    }
    Ok(())
}
