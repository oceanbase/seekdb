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

//! The physical layout is always available. SQL declarations require logical.
mod physical_type;
pub use physical_type::PhysicalType;

#[cfg(feature = "logical")]
pub mod cast;
#[cfg(feature = "logical")]
mod ddl_history;
#[cfg(feature = "logical")]
pub mod declaration;
#[cfg(feature = "logical")]
pub mod expression;
#[cfg(feature = "logical")]
pub mod substring;
#[cfg(feature = "logical")]
mod logical_type;
#[cfg(feature = "logical")]
pub mod query;
#[cfg(feature = "logical")]
mod schema;
#[cfg(feature = "logical")]
pub use ddl_history::is_table_ddl_operation;
#[cfg(feature = "logical")]
pub use declaration::{FloatingDeclarationError, TemporalDeclaration};
#[cfg(feature = "logical")]
pub use expression::CollationCoercibility;
#[cfg(feature = "logical")]
pub use logical_type::{DecimalDeclarationError, LogicalType, LogicalTypeId};
#[cfg(feature = "logical")]
pub use schema::{ColumnDesc, RowLayout};

#[cfg(all(test, feature = "logical"))]
mod enum_set_tests {
    use super::*;
    use charset::TextCollation;
    use std::sync::Arc;

    #[test]
    fn enum_set_definition_includes_order_kind_and_collation() {
        let a = Arc::<[u8]>::from(b"a".as_slice());
        let b = Arc::<[u8]>::from(b"b".as_slice());
        let en = |labels, collation| LogicalType::enumeration(labels, collation).unwrap();
        let rule = TextCollation::C;
        let original = en(vec![a.clone(), b.clone()], rule);
        assert_eq!(original, original.clone());
        assert_ne!(original, en(vec![b.clone(), a.clone()], rule));
        assert_eq!(original.collation(), Some(TextCollation::C));
        assert_ne!(original, LogicalType::set(vec![a, b], rule).unwrap());
    }
}

#[cfg(all(test, feature = "logical"))]
mod lob_tests {
    use super::*;
    #[test]
    fn unit_width_is_distinct_from_payload_capacity() {
        let text = LogicalType::varchar(4, charset::TextCollation::C);
        let binary = LogicalType::varbinary(4);
        assert_eq!((text.max_bytes_per_unit(), text.max_bytes()), (Some(4), Some(16)));
        assert_eq!((binary.max_bytes_per_unit(), binary.max_bytes()), (Some(1), Some(4)));
        assert_eq!(LogicalType::NULL.max_bytes_per_unit(), None);
        assert_eq!(LogicalType::varchar(u32::MAX, charset::TextCollation::C).max_bytes(), None);
    }

    #[test]
    fn width_thresholds_include_one_byte_above_the_assignment_limit() {
        use LogicalTypeId::*;
        for (width, binary, id) in [
            (0, true, Blob),
            (256, true, TinyBlob),
            (257, true, Blob),
            (65_536, true, Blob),
            (65_537, true, MediumBlob),
            (0, false, Text),
            (64, false, TinyText),
            (65, false, Text),
            (16_384, false, Text),
            (16_385, false, MediumText),
            (4_194_304, false, MediumText),
            (4_194_305, false, LongText),
            (134_217_727, false, LongText),
        ] {
            let tier = if binary {
                LogicalTypeId::blob_for_width(width)
            } else {
                LogicalTypeId::text_for_width(width, charset::CharacterSet::Utf8mb4)
            };
            assert_eq!(tier, Ok(id));
        }
        assert_eq!(
            LogicalTypeId::text_for_width(134_217_728, charset::CharacterSet::Utf8mb4),
            Err(134_217_727)
        );
        assert_eq!(
            LogicalTypeId::blob_for_width(u32::MAX),
            Err(536_870_911)
        );
    }
}
