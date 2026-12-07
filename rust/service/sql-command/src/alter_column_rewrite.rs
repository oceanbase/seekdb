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

use crate::column_storage_type::{self, Column, CompareMetadata, EncodingChange};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Number,
    DecimalInt,
    DateOrYear,
    EnumSet,
    Bit,
    Character,
    TimestampOrDatetime,
    Integer,
    Json,
    Collection,
    Other,
}

pub(crate) struct Storage {
    pub column: Column,
    pub kind: Kind,
    pub string: bool,
    pub temporal_family: bool,
    pub string_lob: bool,
    pub lob_storage: bool,
    pub tiny_text: bool,
    pub number: Option<NumberRange>,
    pub decimal_width: i32,
}

#[derive(Clone, Copy)]
pub(crate) struct NumberRange {
    pub whole_digits: i64,
    pub scale: i64,
}

impl NumberRange {
    fn covers(self, source: Self) -> bool {
        self.scale >= source.scale && self.whole_digits >= source.whole_digits
    }
}

pub(crate) struct Change {
    pub source: Storage,
    pub destination: Storage,
    pub max_number_precision: i64,
    pub integer_widening: bool,
    pub string_widening: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Reason<E> {
    Encoding(EncodingChange),
    NonString,
    Metadata(E),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Failure<E> {
    pub offline: bool,
    pub reason: Reason<E>,
}

impl Storage {
    fn is_numeric(&self) -> bool {
        matches!(self.kind, Kind::Number | Kind::DecimalInt)
    }

    fn shrinks(&self, destination: &Self) -> bool {
        if self.string {
            self.column.length > destination.column.length
        } else {
            self.column.precision > destination.column.precision
                || self.column.scale > destination.column.scale
        }
    }
}

impl Change {
    // Mode selection performs the fast paths before storage admission uses the same classifier.
    pub(crate) fn select_mode<C: CompareMetadata>(
        &self,
        compare: &C,
        offline: bool,
    ) -> Result<bool, Failure<C::Error>> {
        if self.source.string_lob != self.destination.string_lob {
            return Ok(true);
        }

        if column_storage_type::exactly_same(&self.source.column, &self.destination.column, compare)
            .map_err(|error| Failure {
                offline,
                reason: Reason::Metadata(error),
            })?
        {
            Ok(false)
        } else {
            self.classify(compare, offline)
        }
    }

    pub(crate) fn classify<C: CompareMetadata>(
        &self,
        compare: &C,
        offline: bool,
    ) -> Result<bool, Failure<C::Error>> {
        let src = &self.source;
        let dst = &self.destination;
        if src.column.physical_type != dst.column.physical_type {
            return self.classify_type_change(offline);
        }

        match src.kind {
            Kind::DateOrYear => Ok(offline),
            Kind::EnumSet => {
                if src.column.members > dst.column.members
                    || src.column.collation != dst.column.collation
                {
                    return Ok(true);
                }
                let extends =
                    column_storage_type::extends_members(&src.column, &dst.column, compare)
                        .map_err(|error| Failure {
                            offline,
                            reason: Reason::Encoding(error),
                        })?;
                Ok(offline || !extends)
            }
            Kind::Collection => {
                // The same collection type overrides the earlier accuracy classification.
                compare
                    .same_collection()
                    .map(|same| !same)
                    .map_err(|error| Failure {
                        offline: true,
                        reason: Reason::Metadata(error),
                    })
            }
            _ => Ok(offline || self.accuracy_requires_rewrite()),
        }
    }

    fn accuracy_requires_rewrite(&self) -> bool {
        let src = &self.source;
        let dst = &self.destination;
        let shrinks = if src.is_numeric() {
            match (src.number, dst.number) {
                (None, Some(_)) => true,
                (Some(source), None) => source.whole_digits > self.max_number_precision,
                (Some(source), Some(destination)) => !destination.covers(source),
                (None, None) => false,
            }
        } else {
            src.kind != Kind::Integer && src.shrinks(dst)
        };
        if shrinks {
            return true;
        }
        match src.kind {
            Kind::Number
            | Kind::Bit
            | Kind::Character
            | Kind::TimestampOrDatetime
            | Kind::Integer
            | Kind::Json => false,
            Kind::DecimalInt => {
                src.column.scale != dst.column.scale || src.decimal_width != dst.decimal_width
            }
            _ => true,
        }
    }

    fn classify_type_change<E>(&self, offline: bool) -> Result<bool, Failure<E>> {
        let src = &self.source;
        let dst = &self.destination;
        let same_category = !(src.tiny_text && dst.lob_storage)
            && ((src.kind == Kind::Integer && dst.kind == Kind::Integer)
                || (src.is_numeric() && dst.is_numeric())
                || (src.string && dst.string)
                || (src.temporal_family && dst.temporal_family));
        if same_category {
            // Physical type changes can stay online only for the shared integer and string conversions.
            return Ok(offline
                || src.shrinks(dst)
                || !(self.integer_widening || self.string_widening)
                || (!src.lob_storage && dst.lob_storage));
        }
        if (src.kind == Kind::Json && dst.string) || (dst.kind == Kind::Json && src.string) {
            return Err(Failure {
                offline,
                reason: Reason::NonString,
            });
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::column_storage_type::Metadata;

    struct Comparison(Result<bool, &'static str>);

    impl CompareMetadata for Comparison {
        type Error = &'static str;

        fn same_member(&self, _: usize) -> bool {
            true
        }

        fn same_collection(&self) -> Result<bool, Self::Error> {
            self.0
        }
    }

    fn storage(kind: Kind, physical_type: i32) -> Storage {
        Storage {
            column: Column {
                physical_type,
                charset: 1,
                collation: 1,
                length: 10,
                length_semantics: 0,
                precision: 8,
                scale: 2,
                members: 0,
                metadata: Metadata::Scalar {
                    ignores_precision: false,
                },
            },
            kind,
            string: kind == Kind::Character,
            temporal_family: matches!(kind, Kind::DateOrYear | Kind::TimestampOrDatetime),
            string_lob: false,
            lob_storage: false,
            tiny_text: false,
            number: Some(NumberRange {
                whole_digits: 6,
                scale: 2,
            }),
            decimal_width: 4,
        }
    }

    fn change(kind: Kind, physical_type: i32) -> Change {
        Change {
            source: storage(kind, physical_type),
            destination: storage(kind, physical_type),
            max_number_precision: 38,
            integer_widening: false,
            string_widening: false,
        }
    }

    #[test]
    fn decimal_same_scale_crossing_the_storage_width_requires_rewrite() {
        let mut change = change(Kind::DecimalInt, 1);
        let compare = Comparison(Ok(true));
        change.destination.column.precision = 9;
        change.destination.number = Some(NumberRange {
            whole_digits: 7,
            scale: 2,
        });
        assert_eq!(change.select_mode(&compare, false), Ok(false));

        change.destination.column.precision = 10;
        change.destination.number = Some(NumberRange {
            whole_digits: 8,
            scale: 2,
        });
        change.destination.decimal_width = 8;
        assert_eq!(change.select_mode(&compare, false), Ok(true));

        change.destination.decimal_width = 4;
        change.destination.column.scale = 4;
        change.destination.number = Some(NumberRange {
            whole_digits: 6,
            scale: 4,
        });
        assert_eq!(change.select_mode(&compare, false), Ok(true));
    }

    #[test]
    fn default_number_and_fixed_whole_and_fractional_ranges() {
        let mut change = change(Kind::Number, 1);
        let compare = Comparison(Ok(true));
        change.source.number = None;
        assert_eq!(change.classify(&compare, false), Ok(true));

        change.source.number = Some(NumberRange {
            whole_digits: 39,
            scale: 2,
        });
        change.destination.number = None;
        assert_eq!(change.classify(&compare, false), Ok(true));

        change.source.number = Some(NumberRange {
            whole_digits: 38,
            scale: 2,
        });
        assert_eq!(change.classify(&compare, false), Ok(false));
        assert_eq!(change.classify(&compare, true), Ok(true));

        change.destination.number = Some(NumberRange {
            whole_digits: 38,
            scale: 1,
        });
        assert_eq!(change.classify(&compare, false), Ok(true));
    }

    #[test]
    fn enum_collation_and_member_count_are_checked_before_charset_failure() {
        let mut change = change(Kind::EnumSet, 1);
        let compare = Comparison(Ok(true));
        change.source.column.members = 2;
        change.destination.column.members = 1;
        change.destination.column.charset = 2;
        assert_eq!(change.classify(&compare, false), Ok(true));

        change.destination.column.members = 2;
        change.destination.column.collation = 2;
        assert_eq!(change.classify(&compare, false), Ok(true));

        change.destination.column.collation = 1;
        assert_eq!(
            change.classify(&compare, false),
            Err(Failure {
                offline: false,
                reason: Reason::Encoding(EncodingChange::Charset),
            })
        );
    }

    #[test]
    fn exact_type_and_collection_can_clear_an_existing_offline_decision() {
        let mut change = change(Kind::Collection, 1);
        change.source.column.metadata = Metadata::Collection;
        let matching = Comparison(Ok(true));
        assert_eq!(change.select_mode(&matching, true), Ok(false));
        assert_eq!(change.classify(&matching, true), Ok(false));
        assert_eq!(
            change.classify(&Comparison(Err("unreadable")), false),
            Err(Failure {
                offline: true,
                reason: Reason::Metadata("unreadable"),
            })
        );
    }

    #[test]
    fn type_changes_preserve_integer_string_and_json_diagnostics() {
        let mut change = change(Kind::Integer, 1);
        let compare = Comparison(Ok(true));
        change.destination.column.physical_type = 2;
        change.integer_widening = true;
        assert_eq!(change.classify(&compare, false), Ok(false));
        change.integer_widening = false;
        assert_eq!(change.classify(&compare, false), Ok(true));

        change.source = storage(Kind::Character, 3);
        change.destination = storage(Kind::Character, 4);
        change.destination.column.length = 20;
        change.destination.column.precision = 1;
        change.string_widening = true;
        assert_eq!(change.classify(&compare, false), Ok(false));
        change.destination.lob_storage = true;
        assert_eq!(change.classify(&compare, false), Ok(true));

        change.destination = storage(Kind::Json, 5);
        assert_eq!(
            change.classify(&compare, false),
            Err(Failure {
                offline: false,
                reason: Reason::NonString,
            })
        );
    }
}
