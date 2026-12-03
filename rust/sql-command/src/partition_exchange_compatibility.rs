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
pub(crate) struct TableFacts {
    pub ddl_allowed: bool,
    pub auxiliary: bool,
    pub matching_table_kind: bool,
    pub matching_basic_options: bool,
    pub matching_compression_and_format: bool,
    pub matching_storage_options: bool,
    pub matching_row_store: bool,
    pub matching_encoding: bool,
    pub has_foreign_keys: bool,
    pub has_autoincrement: bool,
    pub matching_tablet_count: bool,
    pub incoming_partitioned: bool,
    pub base_constraints: usize,
    pub incoming_constraints: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Dependency {
    BasePartitionTablespace,
    IncomingPartitionTablespace,
    Tablespace,
    Rowkey,
    Indexes,
    Lob,
}

#[derive(Clone, Copy)]
pub(crate) struct Column {
    pub skip: bool,
    pub hidden: bool,
}

pub(crate) struct ColumnPair {
    pub matching_names: bool,
    pub matching_mysql_flags: bool,
    pub both_virtual: bool,
    pub matching_shape: bool,
    pub matching_generation: bool,
    pub both_stored: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum Value {
    OriginalDefault,
    CurrentDefault,
    ExtendedType,
    GeneratedExpression,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error<E> {
    Catalog(E),
    TabletCount,
    DdlInProgress,
    Definitions,
    RowFormat,
    ForeignKeys,
    Autoincrement,
    OriginalDefault,
    GeneratedKind,
    Allocation,
}

pub(crate) trait Catalog {
    type Error;

    fn check_dependency(&self, dependency: Dependency) -> Result<(), Self::Error>;
    fn next_column(&mut self, incoming: bool) -> Result<Option<Column>, Self::Error>;
    fn column_pair(&self) -> ColumnPair;
    fn equal_value(&self, value: Value) -> Result<bool, Self::Error>;
    fn check_constraint_slot(&self, incoming: bool, slot: usize) -> Result<(), Self::Error>;
    fn constraint_equal(&self, base: usize, incoming: usize) -> bool;
}

pub(crate) fn validate<C: Catalog>(
    catalog: &mut C, table: TableFacts, data_table: bool,
) -> Result<(), Error<C::Error>> {
    use Dependency::*;

    if data_table {
        if !table.matching_tablet_count {
            return Err(Error::TabletCount);
        }
        catalog.check_dependency(BasePartitionTablespace).map_err(Error::Catalog)?;
        if table.incoming_partitioned {
            catalog.check_dependency(IncomingPartitionTablespace).map_err(Error::Catalog)?;
        }
    }

    if !table.ddl_allowed {
        return Err(Error::DdlInProgress);
    }
    if !table.matching_table_kind {
        return Err(Error::Definitions);
    }
    for dependency in [Tablespace, Rowkey, Indexes, Lob] {
        catalog.check_dependency(dependency).map_err(Error::Catalog)?;
    }
    if !table.matching_basic_options {
        return Err(Error::Definitions);
    }
    if !table.matching_compression_and_format {
        return Err(Error::RowFormat);
    }
    if !table.matching_storage_options {
        return Err(Error::Definitions);
    }
    if !table.matching_row_store {
        return Err(Error::RowFormat);
    }
    if !table.matching_encoding {
        return Err(Error::Definitions);
    }
    if table.has_foreign_keys {
        return Err(Error::ForeignKeys);
    }
    if data_table && table.has_autoincrement {
        return Err(Error::Autoincrement);
    }

    loop {
        let base = next_visible_column(catalog, false)?;
        let incoming = next_visible_column(catalog, true)?;
        match (base, incoming) {
            (None, None) => break,
            (Some(base), Some(incoming)) if base.hidden == incoming.hidden => {
                validate_column(catalog, table.auxiliary)?;
            }
            _ => return Err(Error::Definitions),
        }
    }
    if data_table {
        validate_constraints(catalog, table.base_constraints, table.incoming_constraints)?;
    }
    Ok(())
}

fn next_visible_column<C: Catalog>(catalog: &mut C, incoming: bool) -> Result<Option<Column>, Error<C::Error>> {
    loop {
        let column = catalog.next_column(incoming).map_err(Error::Catalog)?;
        if column.as_ref().is_none_or(|column| !column.skip) {
            return Ok(column);
        }
    }
}

fn validate_column<C: Catalog>(catalog: &C, auxiliary: bool) -> Result<(), Error<C::Error>> {
    use Value::*;

    let pair = catalog.column_pair();
    if (!auxiliary && !pair.matching_names) || !pair.matching_mysql_flags {
        return Err(Error::Definitions);
    }
    if !pair.both_virtual {
        if !catalog.equal_value(OriginalDefault).map_err(Error::Catalog)? {
            return Err(Error::OriginalDefault);
        }
        if !catalog.equal_value(CurrentDefault).map_err(Error::Catalog)? {
            return Err(Error::Definitions);
        }
    }
    if !pair.matching_shape || !catalog.equal_value(ExtendedType).map_err(Error::Catalog)? {
        return Err(Error::Definitions);
    }
    if !pair.matching_generation {
        return Err(Error::GeneratedKind);
    }
    if pair.both_stored && !catalog.equal_value(GeneratedExpression).map_err(Error::Catalog)? {
        return Err(Error::Definitions);
    }
    Ok(())
}

fn validate_constraints<C: Catalog>(
    catalog: &C, base: usize, incoming: usize,
) -> Result<(), Error<C::Error>> {
    if base != incoming {
        return Err(Error::Definitions);
    }
    let mut used = Vec::new();
    used.try_reserve_exact(incoming).map_err(|_| Error::Allocation)?;
    used.resize(incoming, false);
    for slot in 0..base {
        catalog.check_constraint_slot(false, slot).map_err(Error::Catalog)?;
        let mut found = false;
        for (candidate, matched) in used.iter_mut().enumerate() {
            catalog.check_constraint_slot(true, candidate).map_err(Error::Catalog)?;
            if !*matched && catalog.constraint_equal(slot, candidate) {
                *matched = true;
                found = true;
                break;
            }
        }
        if !found {
            return Err(Error::Definitions);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_format_precedes_foreign_keys_and_original_default_precedes_shape() {
        struct Mock { emitted: [bool; 2] }
        impl Catalog for Mock {
            type Error = ();

            fn check_dependency(&self, _: Dependency) -> Result<(), ()> { Ok(()) }
            fn next_column(&mut self, incoming: bool) -> Result<Option<Column>, ()> {
                let slot = usize::from(incoming);
                if std::mem::replace(&mut self.emitted[slot], true) {
                    Ok(None)
                } else {
                    Ok(Some(Column { skip: false, hidden: false }))
                }
            }
            fn column_pair(&self) -> ColumnPair {
                ColumnPair {
                    matching_names: true, matching_mysql_flags: true, both_virtual: false,
                    matching_shape: false, matching_generation: true, both_stored: false,
                }
            }
            fn equal_value(&self, _: Value) -> Result<bool, ()> { Ok(false) }
            fn check_constraint_slot(&self, _: bool, _: usize) -> Result<(), ()> { Ok(()) }
            fn constraint_equal(&self, _: usize, _: usize) -> bool { true }
        }

        let mut catalog = Mock { emitted: [false; 2] };
        let mut facts = TableFacts {
            ddl_allowed: true, auxiliary: false, matching_table_kind: true, matching_basic_options: true,
            matching_compression_and_format: true, matching_storage_options: true, matching_row_store: false,
            matching_encoding: true, has_foreign_keys: true, has_autoincrement: false,
            matching_tablet_count: true, incoming_partitioned: false, base_constraints: 0, incoming_constraints: 0,
        };
        assert_eq!(validate(&mut catalog, facts, true), Err(Error::RowFormat));
        facts.matching_row_store = true;
        assert_eq!(validate(&mut catalog, facts, true), Err(Error::ForeignKeys));
        facts.has_foreign_keys = false;
        assert_eq!(validate(&mut catalog, facts, true), Err(Error::OriginalDefault));
    }
}
