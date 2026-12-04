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
use sql_parser::IndexColumnSyntax;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Diagnostic {
    PrefixType,
    PrefixLength,
    GeneratedPrefix,
    TooLong,
    WrongColumn,
    MissingColumn,
    InvalidColumnId,
    FunctionalLob,
    FunctionalJson,
    Json,
    Collection,
}

pub(crate) fn check_prefix(
    length: i32,
    column_length: i32,
    string_class: bool,
    text_class: bool,
    generated: bool,
) -> Result<(), Diagnostic> {
    if generated {
        Err(Diagnostic::GeneratedPrefix)
    } else if length <= 0 {
        Ok(())
    } else if !string_class && !text_class {
        Err(Diagnostic::PrefixType)
    } else {
        check_prefix_bound(length, column_length)
    }
}

fn check_prefix_bound(length: i32, column_length: i32) -> Result<(), Diagnostic> {
    if length > column_length {
        Err(Diagnostic::PrefixLength)
    } else {
        Ok(())
    }
}

pub(crate) fn inline_admission(
    flavor: IndexFlavor,
    prefix: i32,
    column_length: i32,
    collection: bool,
    forbid_lob: bool,
    hidden: bool,
) -> Result<bool, Diagnostic> {
    check_prefix_bound(prefix, column_length)?;
    if collection && flavor != IndexFlavor::Vector {
        Err(Diagnostic::Collection)
    } else if forbid_lob && !matches!(flavor, IndexFlavor::Fulltext | IndexFlavor::Vector) {
        if hidden {
            Err(Diagnostic::FunctionalLob)
        } else if prefix <= 0 {
            Err(Diagnostic::WrongColumn)
        } else {
            Ok(false)
        }
    } else {
        Ok(true)
    }
}

pub(crate) struct InlineWidth {
    pub total: i64,
    pub limit: i64,
    pub bytes: i64,
    pub column_length: i32,
    pub prefix: i32,
    pub flavor: Option<IndexFlavor>,
}

pub(crate) fn inline_width(input: InlineWidth) -> Result<i64, Diagnostic> {
    let length = if input.prefix > 0 {
        let column_length = i128::from(input.column_length);
        check_prefix_bound(input.prefix, input.column_length)?;
        let scaled = i128::from(input.bytes) * i128::from(input.prefix) / column_length;
        scaled as i64
    } else {
        input.bytes
    };
    let total = match input.flavor {
        Some(_) => input.total.saturating_add(length),
        None => length,
    };
    if total > input.limit
        && !matches!(
            input.flavor,
            Some(IndexFlavor::Fulltext | IndexFlavor::Vector)
        )
    {
        Err(Diagnostic::TooLong)
    } else if length <= 0 {
        Err(Diagnostic::WrongColumn)
    } else {
        Ok(total)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum InlineKeySource {
    Named,
    Generated,
    Multivalue,
}

pub(crate) struct InlineKeyPart {
    pub functional: bool,
    pub prefix: i32,
    pub zero_prefix: bool,
}

pub(crate) struct InlineKeyColumn {
    pub length: i32,
    pub prefix: i32,
    pub collection: bool,
    pub forbid_lob: bool,
    pub hidden: bool,
    pub measure_width: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InlineKeyError<E> {
    Engine(E),
    Key(Diagnostic),
    ZeroPrefix,
}

pub(crate) trait InlineKeyWriter {
    type Error;

    fn begin(&mut self, slot: usize) -> Result<bool, Self::Error>;
    fn bind(&mut self, slot: usize, source: InlineKeySource, prefix: i32) -> Result<(), Self::Error>;
    fn check_vector(&mut self) -> Result<(), Self::Error>;
    fn column(&self) -> Result<InlineKeyColumn, Self::Error>;
    fn check_domain(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn byte_length(&self) -> Result<i64, Self::Error>;
    fn append(&mut self, first: bool) -> Result<(), Self::Error>;
}

pub(crate) fn build_inline_keys<W: InlineKeyWriter>(
    writer: &mut W, flavor: IndexFlavor, limit: i64, parts: impl IntoIterator<Item = InlineKeyPart>,
) -> Result<bool, InlineKeyError<W::Error>> {
    use InlineKeyError::*;
    let mut total = 0;
    let mut functional = false;
    for (slot, part) in parts.into_iter().enumerate() {
        let multivalue = writer.begin(slot).map_err(Engine)?;
        if part.zero_prefix {
            return Err(ZeroPrefix);
        }
        let source = match (part.functional, multivalue) {
            (false, _) => InlineKeySource::Named,
            (true, false) => InlineKeySource::Generated,
            (true, true) => InlineKeySource::Multivalue,
        };
        functional |= part.functional;
        writer.bind(slot, source, part.prefix).map_err(Engine)?;
        if flavor == IndexFlavor::Vector {
            writer.check_vector().map_err(Engine)?;
        }
        let column = writer.column().map_err(Engine)?;
        let check_domain = inline_admission(
            flavor, column.prefix, column.length, column.collection, column.forbid_lob, column.hidden,
        ).map_err(Key)?;
        if check_domain {
            writer.check_domain(slot).map_err(Engine)?;
        }
        if column.measure_width {
            total = inline_width(InlineWidth {
                total, limit, bytes: writer.byte_length().map_err(Engine)?, column_length: column.length,
                prefix: column.prefix, flavor: Some(flavor),
            }).map_err(Key)?;
        }
        writer.append(slot == 0).map_err(Engine)?;
    }
    Ok(functional)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StandaloneKeyDiagnostic {
    Collection,
    ZeroPrefix,
    MultivalueDisabled,
    FunctionalVector,
}

pub(crate) struct StandaloneKeyStart {
    pub flavor: IndexFlavor,
    pub multivalue_expression: bool,
    pub collection: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum StandaloneKeyDomain {
    Fulltext,
    Vector { has_parameters: bool },
    Spatial { count: usize, has_prefix: bool },
}

pub(crate) trait StandaloneKeyWriter {
    type Error;

    fn begin(&mut self, part: &IndexColumnSyntax<'_>) -> Result<StandaloneKeyStart, Self::Error>;
    fn set_multivalue_storage(&mut self);
    fn validate_vector_type(&mut self) -> Result<(), Self::Error>;
    fn check_catalog(&mut self) -> Result<(), Self::Error>;
    fn multivalue_enabled(&self) -> bool;
    fn check_domain(
        &mut self, part: &IndexColumnSyntax<'_>, declared: IndexFlavor, domain: StandaloneKeyDomain,
    ) -> Result<(), Self::Error>;
    fn append(&mut self, prefix: i32) -> Result<(), Self::Error>;
    fn finish_vector(&mut self) -> Result<(), Self::Error>;
    fn diagnose(&self, diagnostic: StandaloneKeyDiagnostic) -> Self::Error;
}

pub(crate) fn build_standalone_keys<'a, W: StandaloneKeyWriter>(
    writer: &mut W,
    declared: IndexFlavor,
    parts: impl ExactSizeIterator<Item = IndexColumnSyntax<'a>>,
    has_vector_parameters: bool,
) -> Result<(), W::Error> {
    use StandaloneKeyDiagnostic::*;
    let count = parts.len();
    let mut has_prefix = false;
    for part in parts {
        let key = writer.begin(&part)?;
        if key.multivalue_expression && key.flavor == IndexFlavor::Multivalue {
            writer.set_multivalue_storage();
        }
        if key.collection {
            if key.flavor != IndexFlavor::Vector {
                return Err(writer.diagnose(Collection));
            }
            writer.validate_vector_type()?;
        }
        let prefix = part.prefix.unwrap_or_default() as i32;
        if part.prefix.is_some() && prefix == 0 {
            return Err(writer.diagnose(ZeroPrefix));
        }
        has_prefix |= prefix != 0;

        writer.check_catalog()?;
        match key.flavor {
            IndexFlavor::Multivalue | IndexFlavor::UniqueMultivalue => {
                if !writer.multivalue_enabled() {
                    return Err(writer.diagnose(MultivalueDisabled));
                }
            }
            IndexFlavor::Fulltext => writer.check_domain(&part, declared, StandaloneKeyDomain::Fulltext)?,
            IndexFlavor::Vector => {
                if part.plain_name.is_none() {
                    return Err(writer.diagnose(FunctionalVector));
                }
                let domain = StandaloneKeyDomain::Vector { has_parameters: has_vector_parameters };
                writer.check_domain(&part, declared, domain)?;
            }
            _ => writer.check_domain(&part, declared, StandaloneKeyDomain::Spatial { count, has_prefix })?,
        }
        writer.append(prefix)?;
    }
    if declared == IndexFlavor::Vector && count != 0 {
        writer.finish_vector()?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OrdinaryKeyStep {
    Prefix,
    Named,
    Expression,
    Append,
    RememberGenerated,
    Publish,
}

pub(crate) struct OrdinaryKey {
    pub prefix: i32,
    pub functional: bool,
    pub column_count: i64,
}

pub(crate) trait OrdinaryKeyWriter {
    type Error;

    fn begin(&mut self, slot: usize) -> OrdinaryKey;
    fn column_count(&self) -> i64;
    fn apply(&mut self, step: OrdinaryKeyStep) -> Result<(), Self::Error>;
}

pub(crate) fn materialize_ordinary_keys<W: OrdinaryKeyWriter>(
    writer: &mut W, count: usize,
) -> Result<(), W::Error> {
    use OrdinaryKeyStep::*;
    for slot in 0..count {
        let key = writer.begin(slot);
        let source = if key.prefix > 0 {
            Prefix
        } else if key.functional {
            Expression
        } else {
            Named
        };
        writer.apply(source)?;
        writer.apply(Append)?;
        if writer.column_count() > key.column_count {
            writer.apply(RememberGenerated)?;
        }
    }
    writer.apply(Publish)
}

pub(crate) struct KeyStorageFacts {
    pub spatial: bool,
    pub dense_vector_or_spiv_aux: bool,
    pub fulltext: bool,
    pub multivalue: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum KeyStorageStep {
    BuildSpatial,
    CheckVector,
    BuildVector,
    BuildFulltext,
    BuildMultivalue,
    BuildOrdinary,
}

pub(crate) trait KeyStorageWriter {
    type Error;

    fn max_column_id(&self) -> u64;
    fn spatial_column_ids(&self) -> [u64; 2];
    fn remember_spatial_column(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn apply(&mut self, step: KeyStorageStep) -> Result<(), Self::Error>;
}

pub(crate) fn materialize_key_storage<W: KeyStorageWriter>(
    writer: &mut W, facts: KeyStorageFacts,
) -> Result<(), W::Error> {
    use KeyStorageStep::*;
    if facts.spatial {
        let existing = writer.max_column_id();
        writer.apply(BuildSpatial)?;
        for (slot, id) in writer.spatial_column_ids().into_iter().enumerate() {
            if id > existing {
                writer.remember_spatial_column(slot)?;
            }
        }
        Ok(())
    } else if facts.dense_vector_or_spiv_aux {
        writer.apply(CheckVector)?;
        writer.apply(BuildVector)
    } else if facts.fulltext {
        writer.apply(BuildFulltext)
    } else if facts.multivalue {
        writer.apply(BuildMultivalue)
    } else {
        writer.apply(BuildOrdinary)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OrdinaryExpressionError {
    Field,
    Geometry,
    Json,
    Lob,
}

pub(crate) struct OrdinaryExpressionFacts {
    pub column_reference: bool,
    pub geometry: bool,
    pub json: bool,
    pub collection: bool,
    pub text: bool,
}

pub(crate) fn validate_ordinary_expression(facts: OrdinaryExpressionFacts) -> Result<(), OrdinaryExpressionError> {
    use OrdinaryExpressionError::*;
    if facts.column_reference {
        Err(Field)
    } else if facts.geometry {
        Err(Geometry)
    } else if facts.json {
        Err(Json)
    } else if facts.collection {
        Err(Field)
    } else if facts.text {
        Err(Lob)
    } else {
        Ok(())
    }
}

pub(crate) struct KeyMember {
    pub id_matches: bool,
    pub prefix: i32,
    pub functional: bool,
    pub text: bool,
    pub forbid_lob: bool,
    pub fulltext: bool,
    pub blob: bool,
    pub extension: bool,
    pub json: bool,
    pub array_component: bool,
    pub string: bool,
    pub string_lob: bool,
    pub vector: bool,
}

pub(crate) trait KeyCatalog {
    type Error;

    fn member(&self, slot: usize) -> Option<KeyMember>;
    fn byte_length(&self, slot: usize) -> Result<i64, Self::Error>;
}

pub(crate) struct KeyContext {
    pub columns: usize,
    pub byte_limit: i64,
    pub fulltext_bytes: i64,
    pub hybrid_vector: bool,
}

pub(crate) enum KeyError<E> {
    Service(E),
    Member { slot: usize, diagnostic: Diagnostic },
}

pub(crate) fn validate_key<C: KeyCatalog>(
    context: KeyContext,
    catalog: &C,
) -> Result<(), KeyError<C::Error>> {
    use Diagnostic::*;
    let mut total = 0i64;
    let mut measured_fulltext = false;
    for slot in 0..context.columns {
        let error = |diagnostic| KeyError::Member { slot, diagnostic };
        let member = catalog.member(slot).ok_or(error(MissingColumn))?;
        if !member.id_matches {
            return Err(error(InvalidColumnId));
        }
        let bytes = if member.prefix > 0 {
            i64::from(member.prefix)
        } else if member.functional && member.text {
            return Err(error(FunctionalLob));
        } else if (member.forbid_lob && !member.fulltext)
            || (member.blob && member.fulltext)
            || member.extension
        {
            return Err(error(WrongColumn));
        } else if member.json {
            if member.array_component {
                continue;
            }
            return Err(error(if member.functional {
                FunctionalJson
            } else {
                Json
            }));
        } else if !member.string {
            continue;
        } else if member.fulltext {
            let bytes = if measured_fulltext {
                0
            } else {
                context.fulltext_bytes
            };
            measured_fulltext = true;
            bytes
        } else if member.string_lob || context.hybrid_vector {
            0
        } else {
            let bytes = catalog.byte_length(slot).map_err(KeyError::Service)?;
            if bytes < 0 || (bytes == 0 && !member.vector) {
                return Err(error(WrongColumn));
            }
            bytes
        };
        total = total.saturating_add(bytes);
        if total > context.byte_limit {
            return Err(error(TooLong));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sql_parser::{parse, ParseMode, SqlMode, StackBounds};

    #[test]
    fn key_storage_records_only_new_spatial_columns_and_stops_on_vector_rejection() {
        use KeyStorageStep::*;

        #[derive(Default)]
        struct Writer {
            steps: Vec<KeyStorageStep>,
            remembered: Vec<usize>,
            reject_vector: bool,
        }
        impl KeyStorageWriter for Writer {
            type Error = KeyStorageStep;

            fn max_column_id(&self) -> u64 { 40 }
            fn spatial_column_ids(&self) -> [u64; 2] { [39, 41] }

            fn remember_spatial_column(&mut self, slot: usize) -> Result<(), Self::Error> {
                self.remembered.push(slot);
                Ok(())
            }

            fn apply(&mut self, step: KeyStorageStep) -> Result<(), Self::Error> {
                self.steps.push(step);
                if self.reject_vector && step == CheckVector { Err(step) } else { Ok(()) }
            }
        }

        let mut writer = Writer::default();
        let mut facts = KeyStorageFacts {
            spatial: true, dense_vector_or_spiv_aux: false, fulltext: false, multivalue: false,
        };
        materialize_key_storage(&mut writer, facts).unwrap();
        assert_eq!(writer.steps, [BuildSpatial]);
        assert_eq!(writer.remembered, [1]);

        facts = KeyStorageFacts {
            spatial: false, dense_vector_or_spiv_aux: true, fulltext: false, multivalue: false,
        };
        writer.steps.clear();
        writer.reject_vector = true;
        assert_eq!(materialize_key_storage(&mut writer, facts), Err(CheckVector));
        assert_eq!(writer.steps, [CheckVector]);
    }

    #[test]
    fn ordinary_keys_record_new_columns_and_publish_only_after_all_keys_bind() {
        use OrdinaryKeyStep::*;

        struct Writer {
            steps: Vec<OrdinaryKeyStep>,
            columns: i64,
            reject_named: bool,
        }

        impl OrdinaryKeyWriter for Writer {
            type Error = OrdinaryKeyStep;

            fn begin(&mut self, slot: usize) -> OrdinaryKey {
                OrdinaryKey {
                    prefix: if slot == 0 { 4 } else { 0 },
                    functional: slot < 2,
                    column_count: self.columns,
                }
            }

            fn column_count(&self) -> i64 {
                self.columns
            }

            fn apply(&mut self, step: OrdinaryKeyStep) -> Result<(), Self::Error> {
                self.steps.push(step);
                if step == Prefix {
                    self.columns += 1;
                }
                if self.reject_named && step == Named {
                    Err(step)
                } else {
                    Ok(())
                }
            }
        }

        let mut writer = Writer { steps: Vec::new(), columns: 3, reject_named: false };
        assert_eq!(materialize_ordinary_keys(&mut writer, 3), Ok(()));
        assert_eq!(writer.steps, [Prefix, Append, RememberGenerated, Expression, Append, Named, Append, Publish]);
        writer.steps.clear();
        writer.reject_named = true;
        assert_eq!(materialize_ordinary_keys(&mut writer, 3), Err(Named));
        assert_eq!(writer.steps, [Prefix, Append, RememberGenerated, Expression, Append, Named]);
    }

    struct StandaloneWriter {
        steps: Vec<(&'static str, i32)>,
        flavor: IndexFlavor,
        collection: bool,
    }

    impl StandaloneKeyWriter for StandaloneWriter {
        type Error = StandaloneKeyDiagnostic;

        fn begin(&mut self, _: &IndexColumnSyntax<'_>) -> Result<StandaloneKeyStart, Self::Error> {
            self.steps.push(("begin", 0));
            Ok(StandaloneKeyStart { flavor: self.flavor, multivalue_expression: false, collection: self.collection })
        }

        fn set_multivalue_storage(&mut self) {
            self.steps.push(("multivalue", 0));
        }

        fn validate_vector_type(&mut self) -> Result<(), Self::Error> {
            self.steps.push(("vector type", 0));
            Ok(())
        }

        fn check_catalog(&mut self) -> Result<(), Self::Error> {
            self.steps.push(("catalog", 0));
            Ok(())
        }

        fn multivalue_enabled(&self) -> bool {
            false
        }

        fn check_domain(
            &mut self, _: &IndexColumnSyntax<'_>, _: IndexFlavor, domain: StandaloneKeyDomain,
        ) -> Result<(), Self::Error> {
            self.steps.push(match domain {
                StandaloneKeyDomain::Spatial { has_prefix, .. } => ("spatial", i32::from(has_prefix)),
                StandaloneKeyDomain::Fulltext => ("fulltext", 0),
                StandaloneKeyDomain::Vector { has_parameters } => ("vector", i32::from(has_parameters)),
            });
            Ok(())
        }

        fn append(&mut self, prefix: i32) -> Result<(), Self::Error> {
            self.steps.push(("append", prefix));
            Ok(())
        }

        fn finish_vector(&mut self) -> Result<(), Self::Error> {
            self.steps.push(("finish vector", 0));
            Ok(())
        }

        fn diagnose(&self, diagnostic: StandaloneKeyDiagnostic) -> Self::Error {
            diagnostic
        }
    }

    fn bind_standalone(writer: &mut StandaloneWriter, sql: &[u8]) -> Result<(), StandaloneKeyDiagnostic> {
        let parsed = parse(sql, SqlMode::default(), ParseMode::Sql, StackBounds { low: 0, high: usize::MAX })
            .ok().unwrap();
        let syntax = parsed.root().create_index().unwrap();
        let declared = writer.flavor;
        build_standalone_keys(writer, declared, syntax.columns(), true)
    }

    #[test]
    fn standalone_rejects_collection_before_zero_prefix_and_catalog_access() {
        let mut writer = StandaloneWriter { steps: Vec::new(), flavor: IndexFlavor::Normal, collection: true };
        let sql = b"CREATE INDEX ix ON t(a(0))";
        assert_eq!(bind_standalone(&mut writer, sql), Err(StandaloneKeyDiagnostic::Collection));
        assert_eq!(writer.steps, [("begin", 0)]);
        writer.steps.clear();
        writer.collection = false;
        assert_eq!(bind_standalone(&mut writer, sql), Err(StandaloneKeyDiagnostic::ZeroPrefix));
        assert_eq!(writer.steps, [("begin", 0)]);
    }

    #[test]
    fn standalone_uses_prior_prefix_and_finishes_vector_after_append() {
        let mut writer = StandaloneWriter { steps: Vec::new(), flavor: IndexFlavor::Normal, collection: false };
        bind_standalone(&mut writer, b"CREATE INDEX ix ON t(a(4),b)").unwrap();
        assert_eq!(writer.steps, [
            ("begin", 0), ("catalog", 0), ("spatial", 1), ("append", 4),
            ("begin", 0), ("catalog", 0), ("spatial", 1), ("append", 0),
        ]);
        writer.steps.clear();
        writer.flavor = IndexFlavor::Vector;
        writer.collection = true;
        bind_standalone(&mut writer, b"CREATE VECTOR INDEX ix ON t(v)").unwrap();
        assert_eq!(writer.steps, [
            ("begin", 0), ("vector type", 0), ("catalog", 0), ("vector", 1), ("append", 0), ("finish vector", 0),
        ]);
    }

    #[derive(Debug, PartialEq, Eq)]
    enum InlineStep {
        Begin(usize),
        Bind(usize, InlineKeySource),
        Vector,
        Domain(usize),
        Append(bool),
    }

    #[derive(Default)]
    struct InlineWriter {
        steps: Vec<InlineStep>,
        generated_array: bool,
        begin_error: Option<i32>,
    }

    impl InlineKeyWriter for InlineWriter {
        type Error = i32;

        fn begin(&mut self, slot: usize) -> Result<bool, i32> {
            self.steps.push(InlineStep::Begin(slot));
            self.begin_error.map_or(Ok(self.generated_array), Err)
        }

        fn bind(&mut self, slot: usize, source: InlineKeySource, _prefix: i32) -> Result<(), i32> {
            self.steps.push(InlineStep::Bind(slot, source));
            Ok(())
        }

        fn check_vector(&mut self) -> Result<(), i32> {
            self.steps.push(InlineStep::Vector);
            Ok(())
        }

        fn column(&self) -> Result<InlineKeyColumn, i32> {
            Ok(InlineKeyColumn {
                length: 10, prefix: 2, collection: false, forbid_lob: false, hidden: false, measure_width: true,
            })
        }

        fn check_domain(&mut self, slot: usize) -> Result<(), i32> {
            self.steps.push(InlineStep::Domain(slot));
            Ok(())
        }

        fn byte_length(&self) -> Result<i64, i32> {
            Ok(40)
        }

        fn append(&mut self, first: bool) -> Result<(), i32> {
            self.steps.push(InlineStep::Append(first));
            Ok(())
        }
    }

    #[test]
    fn inline_keys_select_expression_sources_and_stop_before_an_oversized_append() {
        use InlineKeySource::*;
        use InlineStep::*;
        let mut writer = InlineWriter { generated_array: true, ..InlineWriter::default() };
        let parts = [
            InlineKeyPart { functional: false, prefix: 2, zero_prefix: false },
            InlineKeyPart { functional: true, prefix: 0, zero_prefix: false },
        ];
        assert_eq!(build_inline_keys(&mut writer, IndexFlavor::Normal, 15, parts),
            Err(InlineKeyError::Key(Diagnostic::TooLong)));
        assert_eq!(writer.steps, [
            Begin(0), Bind(0, Named), Domain(0), Append(true),
            Begin(1), Bind(1, Multivalue), Domain(1),
        ]);

        let mut writer = InlineWriter::default();
        let part = InlineKeyPart { functional: true, prefix: 0, zero_prefix: false };
        assert_eq!(build_inline_keys(&mut writer, IndexFlavor::Vector, 16, [part]), Ok(true));
        assert_eq!(writer.steps, [Begin(0), Bind(0, Generated), Vector, Domain(0), Append(true)]);
    }

    #[test]
    fn inline_keys_preserve_expression_error_precedence_over_zero_prefix() {
        let mut writer = InlineWriter { begin_error: Some(-9), ..InlineWriter::default() };
        let part = || InlineKeyPart { functional: false, prefix: 0, zero_prefix: true };
        assert_eq!(build_inline_keys(&mut writer, IndexFlavor::Normal, 16, [part()]),
            Err(InlineKeyError::Engine(-9)));
        assert_eq!(writer.steps, [InlineStep::Begin(0)]);

        writer.begin_error = None;
        writer.steps.clear();
        assert_eq!(build_inline_keys(&mut writer, IndexFlavor::Normal, 16, [part()]),
            Err(InlineKeyError::ZeroPrefix));
        assert_eq!(writer.steps, [InlineStep::Begin(0)]);
    }

    #[test]
    fn inline_width_counts_scaled_bytes_across_prefix_members() {
        let width = |total| InlineWidth {
            total,
            limit: 16384,
            bytes: 10000,
            column_length: 2500,
            prefix: 2048,
            flavor: Some(IndexFlavor::Normal),
        };
        assert_eq!(inline_width(width(8192)), Ok(16384));
        assert_eq!(inline_width(width(8193)), Err(Diagnostic::TooLong));
    }

    #[test]
    fn generated_prefix_keeps_the_diagnostic_of_each_validation_stage() {
        assert_eq!(
            inline_admission(IndexFlavor::Normal, 21, 20, false, false, false),
            Err(Diagnostic::PrefixLength)
        );
        assert_eq!(
            check_prefix(21, 20, true, false, true),
            Err(Diagnostic::GeneratedPrefix)
        );
    }

    #[test]
    fn materialized_key_charges_fulltext_width_once() {
        struct Fulltext;

        impl KeyCatalog for Fulltext {
            type Error = ();

            fn member(&self, _: usize) -> Option<KeyMember> {
                Some(KeyMember {
                    id_matches: true,
                    prefix: 0,
                    functional: false,
                    text: true,
                    forbid_lob: true,
                    fulltext: true,
                    blob: false,
                    extension: false,
                    json: false,
                    array_component: false,
                    string: true,
                    string_lob: false,
                    vector: false,
                })
            }

            fn byte_length(&self, _: usize) -> Result<i64, ()> {
                panic!("fulltext width comes from the catalog limit");
            }
        }

        let context = KeyContext {
            columns: 2,
            byte_limit: 20,
            fulltext_bytes: 20,
            hybrid_vector: false,
        };
        assert!(validate_key(context, &Fulltext).is_ok());
    }
}
