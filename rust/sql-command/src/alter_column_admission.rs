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
pub(crate) enum Mode {
    Online,
    Offline,
}

#[cfg_attr(test, derive(Default))]
pub(crate) struct Table {
    pub supports_alter: bool,
    pub view: bool,
    pub system_id: bool,
    pub has_autoincrement: bool,
    pub index: bool,
    pub column_count: usize,
    pub key_limit: i64,
}

#[cfg_attr(test, derive(Default))]
pub(crate) struct Change {
    pub source_valid: bool,
    pub same_table: bool,
    pub source: Column,
    pub destination: Column,
    pub names_match: bool,
    pub integer_widening: bool,
    pub rowkey: bool,
    pub heap_rowkey: bool,
}

#[cfg_attr(test, derive(Default))]
pub(crate) struct Column {
    pub physical_type: i32,
    pub charset: i32,
    pub collation: i32,
    pub length: i32,
    pub nullable: bool,
    pub autoincrement: bool,
    pub string: bool,
    pub key_string: bool,
    pub large_text: bool,
    pub char_type: bool,
    pub binary_collation: bool,
    pub integer: bool,
    pub geometry: bool,
    pub geometry_type: i32,
    pub srid: u32,
    pub lob_json_or_geometry: bool,
}

pub(crate) struct KeyColumn {
    pub rowkey: bool,
    pub index_key: bool,
    pub string: bool,
    pub string_lob: bool,
}

pub(crate) trait Catalog {
    type Error;

    fn check_accuracy(&mut self) -> Result<bool, Self::Error>;
    fn check_type(&mut self, offline: bool) -> Result<(), Self::Error>;
    fn name_in_use(&self) -> bool;
    fn require_non_null(&mut self);
    fn key_column(&self, slot: usize) -> Result<KeyColumn, Self::Error>;
    fn key_width(&self, slot: usize) -> Result<i64, Self::Error>;
    fn check_row_width(&self) -> Result<(), Self::Error>;
    fn system_restriction(&self, restriction: Restriction);
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Restriction {
    SystemName,
    SystemNullability,
    TruncateLob,
    TruncateString,
    ChangeCharType,
    ChangeBinaryLength,
    ChangeToBinary,
    NarrowInteger,
    GeometryType,
    GeometrySrid,
    Encoding,
    NonStringType,
    SecondAutoincrement,
    RowkeyLob,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error<E> {
    InvalidArgument,
    InvalidSchema,
    DuplicateName,
    SystemRestriction,
    Unsupported(Restriction),
    KeyTooLong(i64),
    Catalog(E),
}

impl Change {
    fn online_type_restriction(&self) -> Option<Restriction> {
        use Restriction::*;

        let src = &self.source;
        let dst = &self.destination;
        let same_type = src.physical_type == dst.physical_type;
        let same_collation = src.collation == dst.collation;
        let both_strings = src.string && dst.string;

        if !((same_type && same_collation)
            || self.integer_widening
            || (both_strings && src.charset == dst.charset && same_collation))
        {
            return Some(if both_strings && !same_collation {
                Encoding
            } else {
                NonStringType
            });
        }
        let src_binary = src.char_type && src.binary_collation;
        let dst_binary = dst.char_type && dst.binary_collation;

        if src.large_text && !same_type && src.length > dst.length {
            Some(TruncateLob)
        } else if src.string && dst.length < src.length {
            Some(TruncateString)
        } else if src.char_type && !dst.char_type {
            Some(ChangeCharType)
        } else if src_binary && dst.length != src.length {
            Some(ChangeBinaryLength)
        } else if dst_binary && !src_binary {
            Some(ChangeToBinary)
        } else if src.integer && dst.integer && !self.integer_widening {
            Some(NarrowInteger)
        } else if src.geometry && src.geometry_type != dst.geometry_type {
            Some(GeometryType)
        } else if src.geometry && src.srid != dst.srid {
            Some(GeometrySrid)
        } else {
            None
        }
    }
}

pub(crate) fn admit<C: Catalog>(
    catalog: &mut C,
    mode: Mode,
    table: &Table,
    change: &Change,
) -> Result<(), Error<C::Error>> {
    if !change.source_valid {
        return Err(Error::InvalidSchema);
    }
    if !change.same_table || !(table.supports_alter || (mode == Mode::Online && table.view)) {
        return Err(Error::InvalidArgument);
    }

    let mut system_restriction = None;
    if mode == Mode::Online {
        if table.system_id {
            system_restriction = if !change.names_match {
                Some(Restriction::SystemName)
            } else if change.source.nullable && !change.destination.nullable {
                Some(Restriction::SystemNullability)
            } else {
                None
            };
            if let Some(restriction) = system_restriction {
                // The original system-table error is emitted even if a later check takes precedence.
                catalog.system_restriction(restriction);
            }
        }
        if let Some(restriction) = change.online_type_restriction() {
            return Err(Error::Unsupported(restriction));
        }
    } else {
        let offline = catalog.check_accuracy().map_err(Error::Catalog)?;
        catalog.check_type(offline).map_err(Error::Catalog)?;
    }

    if catalog.name_in_use() {
        return Err(Error::DuplicateName);
    }
    if mode == Mode::Online
        && !change.source.autoincrement
        && change.destination.autoincrement
        && table.has_autoincrement
    {
        return Err(Error::Unsupported(Restriction::SecondAutoincrement));
    }
    if system_restriction.is_some() {
        return Err(Error::SystemRestriction);
    }
    if change.rowkey {
        if !change.heap_rowkey {
            catalog.require_non_null();
        }
        validate_key(catalog, table, change)?;
    }
    catalog.check_row_width().map_err(Error::Catalog)
}

fn validate_key<C: Catalog>(
    catalog: &C,
    table: &Table,
    change: &Change,
) -> Result<(), Error<C::Error>> {
    if change.source.key_string && change.destination.key_string {
        let mut total = 0i64;
        for slot in 0..table.column_count {
            let column = catalog.key_column(slot).map_err(Error::Catalog)?;
            let key = if table.index {
                column.index_key
            } else {
                column.rowkey
            };
            if key && column.string && !column.string_lob {
                let width = catalog.key_width(slot).map_err(Error::Catalog)?;
                total = total.saturating_add(width);
            }
        }
        if total > table.key_limit {
            return Err(Error::KeyTooLong(table.key_limit));
        }
    } else if change.destination.lob_json_or_geometry {
        return Err(Error::Unsupported(Restriction::RowkeyLob));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct TestCatalog {
        calls: RefCell<Vec<&'static str>>,
        found_name: bool,
        bad_accuracy: bool,
    }

    impl Catalog for TestCatalog {
        type Error = &'static str;

        fn check_accuracy(&mut self) -> Result<bool, Self::Error> {
            self.calls.get_mut().push("accuracy");
            if self.bad_accuracy {
                Err("bad accuracy")
            } else {
                Ok(true)
            }
        }

        fn check_type(&mut self, offline: bool) -> Result<(), Self::Error> {
            assert!(offline);
            self.calls.get_mut().push("type");
            Ok(())
        }

        fn name_in_use(&self) -> bool {
            self.calls.borrow_mut().push("name");
            self.found_name
        }

        fn require_non_null(&mut self) {
            self.calls.get_mut().push("not null");
        }

        fn key_column(&self, slot: usize) -> Result<KeyColumn, Self::Error> {
            Ok(KeyColumn {
                rowkey: slot != 2,
                index_key: slot == 0,
                string: true,
                string_lob: slot == 1,
            })
        }

        fn key_width(&self, slot: usize) -> Result<i64, Self::Error> {
            assert_eq!(slot, 0);
            self.calls.borrow_mut().push("key width");
            Ok(64)
        }

        fn check_row_width(&self) -> Result<(), Self::Error> {
            self.calls.borrow_mut().push("row width");
            Ok(())
        }

        fn system_restriction(&self, restriction: Restriction) {
            assert_eq!(restriction, Restriction::SystemName);
            self.calls.borrow_mut().push("system name");
        }
    }

    fn valid_change() -> Change {
        Change {
            same_table: true,
            source_valid: true,
            names_match: true,
            ..Change::default()
        }
    }

    #[test]
    fn rejects_online_type_before_looking_up_name_but_reports_system_restriction() {
        let mut catalog = TestCatalog {
            found_name: true,
            ..TestCatalog::default()
        };
        let table = Table {
            supports_alter: true,
            system_id: true,
            ..Table::default()
        };
        let mut change = valid_change();
        change.names_match = false;
        change.source.string = true;
        change.destination.string = true;
        change.source.length = 10;
        change.destination.length = 9;

        assert_eq!(
            admit(&mut catalog, Mode::Online, &table, &change),
            Err(Error::Unsupported(Restriction::TruncateString))
        );
        assert_eq!(*catalog.calls.get_mut(), ["system name"]);

        change.destination.length = 10;
        catalog.calls.get_mut().clear();
        assert_eq!(
            admit(&mut catalog, Mode::Online, &table, &change),
            Err(Error::DuplicateName)
        );
        assert_eq!(*catalog.calls.get_mut(), ["system name", "name"]);

        catalog.found_name = false;
        assert_eq!(
            admit(&mut catalog, Mode::Online, &table, &change),
            Err(Error::SystemRestriction)
        );
    }

    #[test]
    fn offline_checks_accuracy_before_type_and_duplicate_before_mutation() {
        let mut catalog = TestCatalog {
            bad_accuracy: true,
            found_name: true,
            ..TestCatalog::default()
        };
        let table = Table {
            supports_alter: true,
            ..Table::default()
        };
        let mut change = valid_change();
        change.rowkey = true;

        assert_eq!(
            admit(&mut catalog, Mode::Offline, &table, &change),
            Err(Error::Catalog("bad accuracy"))
        );
        assert_eq!(*catalog.calls.get_mut(), ["accuracy"]);

        catalog.bad_accuracy = false;
        catalog.calls.get_mut().clear();
        assert_eq!(
            admit(&mut catalog, Mode::Offline, &table, &change),
            Err(Error::DuplicateName)
        );
        assert_eq!(*catalog.calls.get_mut(), ["accuracy", "type", "name"]);
    }

    #[test]
    fn only_counts_real_non_lob_key_columns_before_checking_row_width() {
        let mut catalog = TestCatalog::default();
        let mut table = Table {
            supports_alter: true,
            index: true,
            column_count: 3,
            key_limit: 63,
            ..Table::default()
        };
        let mut change = valid_change();
        change.rowkey = true;
        change.source.key_string = true;
        change.destination.key_string = true;

        assert_eq!(
            admit(&mut catalog, Mode::Online, &table, &change),
            Err(Error::KeyTooLong(63))
        );
        assert_eq!(*catalog.calls.get_mut(), ["name", "not null", "key width"]);

        table.key_limit = 64;
        table.index = false;
        change.heap_rowkey = true;
        catalog.calls.get_mut().clear();
        assert_eq!(admit(&mut catalog, Mode::Online, &table, &change), Ok(()));
        assert_eq!(*catalog.calls.get_mut(), ["name", "key width", "row width"]);
    }
}
