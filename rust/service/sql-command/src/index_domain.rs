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

use crate::index_definition::IndexFlavor;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Diagnostic {
    MissingColumn,
    SpatialNeedsGeometry,
    SpatialFlavor,
    SpatialKeyCount,
    SpatialPrefix,
    SpatialGenerated,
    SpatialOrder,
    SpatialNullable,
    SpatialExpression,
    FunctionalField,
    InvalidColumn,
    VectorGenerated,
    VectorType,
    VectorDimension,
    VectorParameters,
    FulltextType,
}

pub(crate) struct SpatialColumn {
    pub geometry: bool,
    pub key_count: i64,
    pub prefix: bool,
    pub virtual_generated: bool,
    pub explicit_order: bool,
    pub nullable: bool,
}

pub(crate) fn spatial_column(
    declared: IndexFlavor,
    effective: IndexFlavor,
    column: Option<SpatialColumn>,
) -> Result<IndexFlavor, Diagnostic> {
    use Diagnostic::*;
    use IndexFlavor::{Normal, Spatial};
    let Some(column) = column else {
        return if declared == Spatial { Err(MissingColumn) } else { Ok(effective) };
    };
    let effective = match (declared, column.geometry) {
        (Normal | Spatial, true) => Spatial,
        (Spatial, false) => return Err(SpatialNeedsGeometry),
        (_, true) => return Err(SpatialFlavor),
        (_, false) => effective,
    };
    if effective == Spatial {
        if column.key_count != 1 {
            return Err(SpatialKeyCount);
        }
        if column.prefix {
            return Err(SpatialPrefix);
        }
        if column.virtual_generated {
            return Err(SpatialGenerated);
        }
        if column.explicit_order {
            return Err(SpatialOrder);
        }
        if column.nullable {
            return Err(SpatialNullable);
        }
    }
    Ok(effective)
}

pub(crate) fn functional_key(
    declared: IndexFlavor,
    column_reference: bool,
    inline_result: Option<(bool, bool)>,
) -> Result<(), Diagnostic> {
    let (geometry, collection) = inline_result.unwrap_or_default();
    if column_reference {
        Err(Diagnostic::FunctionalField)
    } else if geometry || declared == IndexFlavor::Spatial {
        Err(Diagnostic::SpatialExpression)
    } else if inline_result.is_some() && (collection || declared == IndexFlavor::Vector) {
        Err(Diagnostic::FunctionalField)
    } else {
        Ok(())
    }
}

pub(crate) enum VectorColumn {
    OtherIndex,
    Text,
    Collection,
}

pub(crate) fn vector_column(
    declared: IndexFlavor,
    valid: bool,
    generated: bool,
    collection: bool,
    text: bool,
) -> Result<VectorColumn, Diagnostic> {
    if declared != IndexFlavor::Vector {
        Ok(VectorColumn::OtherIndex)
    } else if !valid {
        Err(Diagnostic::InvalidColumn)
    } else if generated {
        Err(Diagnostic::VectorGenerated)
    } else if text {
        Ok(VectorColumn::Text)
    } else if collection {
        Ok(VectorColumn::Collection)
    } else {
        Err(Diagnostic::VectorType)
    }
}

pub(crate) fn vector_options(
    dense_dimension: Option<i64>,
    max_dimension: i64,
    has_parameters: bool,
) -> Result<(), Diagnostic> {
    if dense_dimension.is_some_and(|dimension| dimension > max_dimension) {
        Err(Diagnostic::VectorDimension)
    } else if !has_parameters {
        Err(Diagnostic::VectorParameters)
    } else {
        Ok(())
    }
}

pub(crate) fn fulltext_column(declared: IndexFlavor, valid: bool, text: bool) -> Result<(), Diagnostic> {
    if !valid {
        Err(Diagnostic::InvalidColumn)
    } else if declared == IndexFlavor::Fulltext && !text {
        Err(Diagnostic::FulltextType)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spatial_order_precedes_nullability() {
        let column = SpatialColumn {
            geometry: true, key_count: 1, prefix: false, virtual_generated: false,
            explicit_order: true, nullable: true,
        };
        assert!(matches!(spatial_column(IndexFlavor::Spatial, IndexFlavor::Spatial, Some(column)),
            Err(Diagnostic::SpatialOrder)));
    }

    #[test]
    fn oversized_dense_vector_precedes_missing_parameters() {
        assert_eq!(vector_options(Some(4097), 4096, false), Err(Diagnostic::VectorDimension));
        assert_eq!(vector_options(Some(4096), 4096, false), Err(Diagnostic::VectorParameters));
        assert_eq!(vector_options(None, 4096, true), Ok(()));
    }
}
