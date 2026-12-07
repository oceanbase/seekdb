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

use crate::column_storage_type::{self, Column, CompareMetadata, Metadata};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Number,
    Integer,
    Text,
    Bit,
    Char,
    Varchar,
    Varbinary,
    EnumSet,
    DateTime,
    Timestamp,
    Other,
}

pub(crate) struct Storage {
    pub column: Column,
    pub kind: Kind,
    pub string: bool,
    pub physical_char: bool,
    pub physical_varchar: bool,
    pub metadata_type: i32,
    pub float_class: bool,
    pub signed_float: bool,
    pub accuracy_length: i32,
}

pub(crate) struct Change {
    pub source: Storage,
    pub destination: Storage,
    pub column_id: u64,
    pub rowkey: bool,
    pub partition_key: bool,
    pub generated_dependents: bool,
    pub forbids_key_lob: bool,
    pub integer_widening: bool,
}

pub(crate) struct Index {
    pub vector: bool,
    pub builtin_vector: bool,
    pub rowkey_count: usize,
}

pub(crate) struct IndexKey {
    pub id: u64,
    pub vector_vid: bool,
}

pub(crate) trait Catalog: CompareMetadata {
    fn refresh_indexes(&mut self) -> Result<usize, Self::Error>;
    fn load_index(&mut self, slot: usize) -> Result<Index, Self::Error>;
    fn vector_key(&self, slot: usize) -> Result<IndexKey, Self::Error>;
    fn data_column_depends_on(&self, id: u64, source: u64) -> Result<bool, Self::Error>;
    fn index_contains(&mut self, id: u64) -> Result<bool, Self::Error>;
    fn foreign_key(&self, id: u64) -> bool;
    fn check_constraint(&self, id: u64) -> bool;
    fn prefix_index_depends_on_source(&self) -> Result<bool, Self::Error>;
    fn read_triggers(&self) -> Result<(), Self::Error>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FloatType {
    pub double: bool,
    pub signed: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Error<E> {
    Catalog(E),
    KeyLob,
    VectorType,
    ForeignKeyType,
    ForeignKeyPrecision(Option<FloatType>),
    CheckConstraint,
    PrefixIndex,
    ForeignKeyEncoding,
}

impl Change {
    fn same_layout(&self) -> bool {
        self.source.column.physical_type == self.destination.column.physical_type
    }

    fn changes_encoding(&self) -> bool {
        (self.source.string || self.source.kind == Kind::EnumSet)
            && (self.source.column.collation != self.destination.column.collation
                || self.source.column.charset != self.destination.column.charset)
    }

    fn requires_key_rewrite(&self, indexed: bool) -> bool {
        let src = self.source.kind;
        let dst = self.destination.kind;
        let both_char = src == Kind::Char && dst == Kind::Char;
        let keeps_key_format = src == Kind::Number
            || (matches!(
                src,
                Kind::Text
                    | Kind::Bit
                    | Kind::Varchar
                    | Kind::Varbinary
                    | Kind::EnumSet
                    | Kind::DateTime
            ) && self.same_layout())
            || src == Kind::Timestamp
            || dst == Kind::DateTime
            || (both_char && !self.generated_dependents)
            || (src == Kind::Integer && dst == Kind::Integer);

        (!keeps_key_format && (self.rowkey || self.partition_key || indexed))
            || (both_char && self.generated_dependents)
            || self.changes_encoding()
    }

    fn check_foreign_key<E>(&self) -> Result<(), Error<E>> {
        let src = &self.source;
        let dst = &self.destination;
        let mut mapped = None;
        let same_type = if dst.float_class {
            let float_type = |column: &Storage| FloatType {
                double: column.column.precision >= 25,
                signed: src.signed_float,
            };
            let old_type = float_type(src);
            mapped = Some(old_type);
            old_type == float_type(dst)
        } else {
            self.same_layout()
        };
        if !same_type {
            return Err(Error::ForeignKeyType);
        }
        if !src.float_class
            && (src.kind != Kind::Varchar || dst.accuracy_length < src.accuracy_length)
        {
            return Err(Error::ForeignKeyPrecision(mapped));
        }
        Ok(())
    }
}

pub(crate) fn validate<C: Catalog>(
    catalog: &mut C,
    change: &Change,
    offline: &mut bool,
) -> Result<(), Error<C::Error>> {
    if change.rowkey && change.forbids_key_lob {
        return Err(Error::KeyLob);
    }
    let indexed = check_indexes(catalog, change)?;
    let same_type = |catalog: &C| {
        column_storage_type::exactly_same(
            &change.source.column,
            &change.destination.column,
            catalog,
        )
        .map_err(Error::Catalog)
    };
    if !same_type(catalog)? && change.requires_key_rewrite(indexed) {
        *offline = true;
    }

    let has_foreign_key = catalog.foreign_key(change.column_id);
    if same_type(catalog)? {
        return Ok(());
    }
    if has_foreign_key {
        change.check_foreign_key()?;
    }
    if catalog.check_constraint(change.column_id) && !change.integer_widening {
        return Err(Error::CheckConstraint);
    }
    if *offline
        && catalog
            .prefix_index_depends_on_source()
            .map_err(Error::Catalog)?
    {
        return if change.source.physical_char
            && change.destination.physical_varchar
            && change.source.column.length == change.destination.column.length
        {
            Ok(())
        } else {
            Err(Error::PrefixIndex)
        };
    }
    if has_foreign_key && change.changes_encoding() {
        return Err(Error::ForeignKeyEncoding);
    }
    if *offline {
        catalog.read_triggers().map_err(Error::Catalog)?;
    }
    Ok(())
}

fn check_indexes<C: Catalog>(catalog: &mut C, change: &Change) -> Result<bool, Error<C::Error>> {
    if has_vector_dependency(catalog, change.column_id).map_err(Error::Catalog)? {
        let same_type = if change.source.column.metadata == Metadata::Collection
            && change.destination.column.metadata == Metadata::Collection
        {
            catalog.same_collection().map_err(Error::Catalog)?
        } else {
            change.same_layout() && change.source.metadata_type == change.destination.metadata_type
        };
        if !same_type {
            return Err(Error::VectorType);
        }
    }

    let mut indexed = false;
    for slot in 0..catalog.refresh_indexes().map_err(Error::Catalog)? {
        let index = catalog.load_index(slot).map_err(Error::Catalog)?;
        indexed |= catalog
            .index_contains(change.column_id)
            .map_err(Error::Catalog)?;
        if indexed && !index.vector && change.forbids_key_lob {
            return Err(Error::KeyLob);
        }
    }
    Ok(indexed)
}

fn has_vector_dependency<C: Catalog>(catalog: &mut C, source: u64) -> Result<bool, C::Error> {
    for slot in 0..catalog.refresh_indexes()? {
        let index = catalog.load_index(slot)?;
        if !index.vector || index.builtin_vector {
            continue;
        }
        for key in 0..index.rowkey_count {
            let key = catalog.vector_key(key)?;
            if !key.vector_vid && catalog.data_column_depends_on(key.id, source)? {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[derive(Default)]
    struct TestCatalog {
        calls: RefCell<Vec<&'static str>>,
        indexes: Vec<(bool, bool)>,
        current: usize,
        foreign: bool,
        check: bool,
        prefix: bool,
    }

    impl CompareMetadata for TestCatalog {
        type Error = &'static str;

        fn same_member(&self, _: usize) -> bool {
            true
        }
        fn same_collection(&self) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    impl Catalog for TestCatalog {
        fn refresh_indexes(&mut self) -> Result<usize, Self::Error> {
            self.calls.get_mut().push("index list");
            Ok(self.indexes.len())
        }

        fn load_index(&mut self, slot: usize) -> Result<Index, Self::Error> {
            self.current = slot;
            let (vector, _) = self.indexes[slot];
            Ok(Index {
                vector,
                builtin_vector: false,
                rowkey_count: usize::from(vector),
            })
        }

        fn vector_key(&self, _: usize) -> Result<IndexKey, Self::Error> {
            Ok(IndexKey {
                id: 2,
                vector_vid: false,
            })
        }

        fn data_column_depends_on(&self, _: u64, _: u64) -> Result<bool, Self::Error> {
            self.calls.borrow_mut().push("vector dependency");
            Ok(false)
        }

        fn index_contains(&mut self, _: u64) -> Result<bool, Self::Error> {
            self.calls.get_mut().push("index member");
            Ok(self.indexes[self.current].1)
        }

        fn foreign_key(&self, _: u64) -> bool {
            self.calls.borrow_mut().push("foreign");
            self.foreign
        }

        fn check_constraint(&self, _: u64) -> bool {
            self.calls.borrow_mut().push("check");
            self.check
        }

        fn prefix_index_depends_on_source(&self) -> Result<bool, Self::Error> {
            self.calls.borrow_mut().push("prefix");
            Ok(self.prefix)
        }

        fn read_triggers(&self) -> Result<(), Self::Error> {
            self.calls.borrow_mut().push("triggers");
            Ok(())
        }
    }

    fn storage(kind: Kind, physical_type: i32) -> Storage {
        Storage {
            column: Column {
                physical_type,
                charset: 1,
                collation: 1,
                length: 12,
                length_semantics: 1,
                precision: 0,
                scale: 0,
                members: 0,
                metadata: Metadata::String,
            },
            kind,
            string: matches!(kind, Kind::Char | Kind::Varchar),
            physical_char: kind == Kind::Char,
            physical_varchar: kind == Kind::Varchar,
            metadata_type: physical_type,
            float_class: false,
            signed_float: false,
            accuracy_length: 12,
        }
    }

    fn change(source: Kind, destination: Kind) -> Change {
        Change {
            source: storage(source, 1),
            destination: storage(destination, if source == destination { 1 } else { 2 }),
            column_id: 1,
            rowkey: false,
            partition_key: false,
            generated_dependents: false,
            forbids_key_lob: false,
            integer_widening: false,
        }
    }

    #[test]
    fn rowkey_lob_precedes_catalog_and_vector_membership_persists_across_indexes() {
        let mut change = change(Kind::Other, Kind::Text);
        let mut catalog = TestCatalog {
            indexes: vec![(true, true), (false, false)],
            ..TestCatalog::default()
        };
        change.forbids_key_lob = true;
        change.rowkey = true;
        assert_eq!(
            validate(&mut catalog, &change, &mut false),
            Err(Error::KeyLob)
        );
        assert!(catalog.calls.get_mut().is_empty());

        change.rowkey = false;
        assert_eq!(
            validate(&mut catalog, &change, &mut false),
            Err(Error::KeyLob)
        );
        assert_eq!(
            *catalog.calls.get_mut(),
            [
                "index list",
                "vector dependency",
                "index list",
                "index member",
                "index member"
            ]
        );
    }

    #[test]
    fn key_metadata_is_read_even_for_an_identical_type() {
        let mut catalog = TestCatalog {
            indexes: vec![(false, true)],
            check: true,
            ..TestCatalog::default()
        };
        let change = change(Kind::Varchar, Kind::Varchar);
        let mut offline = true;
        assert_eq!(validate(&mut catalog, &change, &mut offline), Ok(()));
        assert!(offline);
        assert_eq!(
            *catalog.calls.get_mut(),
            ["index list", "index list", "index member", "foreign"]
        );
    }

    #[test]
    fn foreign_key_precedes_check_and_prefix_exception_skips_trigger_read() {
        let mut catalog = TestCatalog {
            foreign: true,
            check: true,
            prefix: true,
            ..TestCatalog::default()
        };
        let change = change(Kind::Char, Kind::Varchar);
        assert_eq!(
            validate(&mut catalog, &change, &mut true),
            Err(Error::ForeignKeyType)
        );
        assert_eq!(
            *catalog.calls.get_mut(),
            ["index list", "index list", "foreign"]
        );

        catalog.calls.get_mut().clear();
        catalog.foreign = false;
        catalog.check = false;
        assert_eq!(validate(&mut catalog, &change, &mut true), Ok(()));
        assert_eq!(
            *catalog.calls.get_mut(),
            ["index list", "index list", "foreign", "check", "prefix"]
        );
    }

    #[test]
    fn generated_char_dependency_changes_mode_before_trigger_lookup() {
        let mut catalog = TestCatalog::default();
        let mut change = change(Kind::Char, Kind::Char);
        change.generated_dependents = true;
        change.destination.column.length = 14;
        let mut offline = false;
        assert_eq!(validate(&mut catalog, &change, &mut offline), Ok(()));
        assert!(offline);
        assert_eq!(
            *catalog.calls.get_mut(),
            [
                "index list",
                "index list",
                "foreign",
                "check",
                "prefix",
                "triggers"
            ]
        );
    }

    #[test]
    fn foreign_key_compares_float_storage_at_the_precision_boundary() {
        let mut change = change(Kind::Other, Kind::Other);
        change.destination.column.physical_type = 2;
        change.source.float_class = true;
        change.source.signed_float = true;
        change.destination.float_class = true;
        change.source.column.precision = 24;
        change.destination.column.precision = 25;
        assert_eq!(change.check_foreign_key::<()>(), Err(Error::ForeignKeyType));
        change.source.column.precision = 26;
        assert_eq!(change.check_foreign_key::<()>(), Ok(()));

        change.source.float_class = false;
        change.source.signed_float = false;
        assert_eq!(
            change.check_foreign_key::<()>(),
            Err(Error::ForeignKeyPrecision(Some(FloatType {
                double: true,
                signed: false
            })))
        );
    }
}
