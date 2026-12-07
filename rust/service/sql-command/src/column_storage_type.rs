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
pub(crate) enum Metadata {
    EnumSet,
    Collection,
    String,
    Scalar { ignores_precision: bool },
}

pub(crate) struct Column {
    pub physical_type: i32,
    pub charset: i32,
    pub collation: i32,
    pub length: i32,
    pub length_semantics: i32,
    pub precision: i32,
    pub scale: i32,
    pub members: usize,
    pub metadata: Metadata,
}

pub(crate) trait CompareMetadata {
    type Error;

    fn same_member(&self, position: usize) -> bool;
    fn same_collection(&self) -> Result<bool, Self::Error>;
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EncodingChange {
    Charset,
    Collation,
}

pub(crate) fn extends_members(
    old: &Column,
    new: &Column,
    compare: &impl CompareMetadata,
) -> Result<bool, EncodingChange> {
    if old.charset != new.charset {
        return Err(EncodingChange::Charset);
    }
    if old.collation != new.collation {
        return Err(EncodingChange::Collation);
    }
    Ok(new.members >= old.members && (0..old.members).all(|index| compare.same_member(index)))
}

pub(crate) fn exactly_same<C: CompareMetadata>(
    old: &Column,
    new: &Column,
    compare: &C,
) -> Result<bool, C::Error> {
    if old.physical_type != new.physical_type {
        return Ok(false);
    }

    let same = match old.metadata {
        Metadata::EnumSet => {
            extends_members(old, new, compare).unwrap_or(false) && old.members == new.members
        }
        Metadata::Collection => return compare.same_collection(),
        Metadata::String => {
            old.charset == new.charset
                && old.collation == new.collation
                && old.length == new.length
                && old.length_semantics == new.length_semantics
        }
        Metadata::Scalar { ignores_precision } => {
            (ignores_precision || old.precision == new.precision) && old.scale == new.scale
        }
    };
    Ok(same)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Members<'a>(&'a [&'a str], &'a [&'a str]);

    impl CompareMetadata for Members<'_> {
        type Error = ();

        fn same_member(&self, position: usize) -> bool {
            self.0[position] == self.1[position]
        }

        fn same_collection(&self) -> Result<bool, Self::Error> {
            Ok(self.0 == self.1)
        }
    }

    #[test]
    fn distinguishes_members_added_at_end_from_same_type_or_reordered_members() {
        let old = Column {
            physical_type: 1,
            charset: 1,
            collation: 1,
            length: 0,
            length_semantics: 0,
            precision: 0,
            scale: 0,
            members: 2,
            metadata: Metadata::EnumSet,
        };
        let mut new = Column { members: 3, ..old };
        let extends = Members(&["red", "blue"], &["red", "blue", "green"]);
        assert_eq!(extends_members(&old, &new, &extends), Ok(true));
        assert_eq!(exactly_same(&old, &new, &extends), Ok(false));

        new.members = 2;
        let same = Members(&["red", "blue"], &["red", "blue"]);
        assert_eq!(exactly_same(&old, &new, &same), Ok(true));
        let reordered = Members(&["red", "blue"], &["blue", "red"]);
        assert_eq!(extends_members(&old, &new, &reordered), Ok(false));
        assert_eq!(exactly_same(&old, &new, &reordered), Ok(false));

        new.charset = 2;
        new.collation = 2;
        assert_eq!(
            extends_members(&old, &new, &same),
            Err(EncodingChange::Charset)
        );
        assert_eq!(exactly_same(&old, &new, &same), Ok(false));
    }

    #[test]
    fn compares_storage_widths_and_numeric_precision_independently() {
        let members = Members(&[], &[]);
        let old = Column {
            physical_type: 1,
            charset: 1,
            collation: 1,
            length: 16,
            length_semantics: 1,
            precision: 5,
            scale: 2,
            members: 0,
            metadata: Metadata::String,
        };
        let changed_length = Column {
            length_semantics: 2,
            ..old
        };
        assert_eq!(exactly_same(&old, &changed_length, &members), Ok(false));

        let old = Column {
            metadata: Metadata::Scalar {
                ignores_precision: false,
            },
            ..old
        };
        let new = Column {
            precision: 9,
            ..old
        };
        assert_eq!(exactly_same(&old, &new, &members), Ok(false));

        let old = Column {
            metadata: Metadata::Scalar {
                ignores_precision: true,
            },
            ..old
        };
        assert_eq!(exactly_same(&old, &new, &members), Ok(true));
        let new = Column { scale: 3, ..new };
        assert_eq!(exactly_same(&old, &new, &members), Ok(false));
    }
}
