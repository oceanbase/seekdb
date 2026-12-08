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
pub(crate) enum Layout {
    Ordinary,
    Vector,
    DocRowkey,
    RowkeyDoc,
    Fulltext,
    Multivalue,
}

pub(crate) enum RouteError {
    InvalidDataSchema,
    InvalidAuxiliary,
}

pub(crate) struct RouteFacts {
    pub check_data_schema: bool,
    pub valid_data_schema: bool,
    pub vector: bool,
    pub text_or_multivalue: bool,
    pub doc_rowkey: bool,
    pub rowkey_doc: bool,
    pub fulltext_words: bool,
    pub multivalue: bool,
}

pub(crate) fn layout(facts: RouteFacts) -> Result<Layout, RouteError> {
    use Layout::*;
    if facts.check_data_schema && !facts.valid_data_schema {
        Err(RouteError::InvalidDataSchema)
    } else if facts.vector {
        Ok(Vector)
    } else if !facts.text_or_multivalue {
        Ok(Ordinary)
    } else if facts.doc_rowkey {
        Ok(DocRowkey)
    } else if facts.rowkey_doc {
        Ok(RowkeyDoc)
    } else if facts.fulltext_words {
        Ok(Fulltext)
    } else if facts.multivalue {
        Ok(Multivalue)
    } else {
        Err(RouteError::InvalidAuxiliary)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Role {
    Key,
    BaseRowkey,
    Storing,
    HiddenStoring,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Finalize {
    RecordKeyCounts,
    AppendShadowPrimaryKeys,
    RecordRowkeyCount,
    AppendHeapPartitionKeys,
    SortById,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Diagnostic {
    MissingKey,
    MissingColumn,
    WrongColumn,
    FunctionalLob,
    FunctionalJson,
    Json,
}

pub(crate) struct Column {
    pub forbid_lob: bool,
    pub functional: bool,
    pub extension: bool,
    pub json: bool,
    pub collection: bool,
    pub geometry: bool,
}

fn validate(role: Role, column: Option<Column>) -> Result<(), Diagnostic> {
    use Diagnostic::*;
    let key = role == Role::Key;
    let column = column.ok_or(if key { MissingKey } else { MissingColumn })?;
    if column.forbid_lob {
        return Err(if key && column.functional { FunctionalLob } else { WrongColumn });
    }
    if column.extension {
        return Err(WrongColumn);
    }
    if column.json {
        return Err(if key && column.functional { FunctionalJson } else { Json });
    }
    if matches!(role, Role::Storing | Role::HiddenStoring) && (column.collection || column.geometry) {
        return Err(WrongColumn);
    }
    Ok(())
}

pub(crate) struct OrdinaryLayout {
    pub unique: bool,
    pub heap: bool,
    pub global: bool,
    pub key_count: usize,
    pub base_rowkey_count: usize,
    pub storing_count: usize,
    pub hidden_storing_count: usize,
}

pub(crate) trait ColumnWriter {
    type Error;

    fn read(&mut self, role: Role, slot: usize) -> Result<Option<Column>, Self::Error>;
    fn append(&mut self, role: Role, rowkey: bool) -> Result<(), Self::Error>;
    fn finalize(&mut self, step: Finalize) -> Result<(), Self::Error>;
    fn diagnose(&self, role: Role, diagnostic: Diagnostic) -> Self::Error;
}

pub(crate) fn assemble<W: ColumnWriter>(
    writer: &mut W,
    layout: OrdinaryLayout,
) -> Result<(), W::Error> {
    use Finalize::*;
    use Role::*;
    fn append_columns<W: ColumnWriter>(
        writer: &mut W, role: Role, count: usize, rowkey: bool,
    ) -> Result<(), W::Error> {
        for slot in 0..count {
            let column = writer.read(role, slot)?;
            validate(role, column).map_err(|error| writer.diagnose(role, error))?;
            writer.append(role, rowkey)?;
        }
        Ok(())
    }

    append_columns(writer, Key, layout.key_count, true)?;
    writer.finalize(RecordKeyCounts)?;
    if layout.unique {
        writer.finalize(AppendShadowPrimaryKeys)?;
    }

    append_columns(writer, BaseRowkey, layout.base_rowkey_count, !layout.unique)?;
    if !layout.unique {
        writer.finalize(RecordRowkeyCount)?;
    }
    if layout.heap && layout.global {
        writer.finalize(AppendHeapPartitionKeys)?;
    }

    append_columns(writer, Storing, layout.storing_count, false)?;
    append_columns(writer, HiddenStoring, layout.hidden_storing_count, false)?;
    writer.finalize(SortById)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShadowSource {
    Partition,
    Subpartition,
    BaseRowkey,
    Dependencies,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ShadowError {
    InvalidDataSchema,
    Unexpected,
    MissingColumn,
    WrongColumn,
    Json,
}

pub(crate) struct ShadowColumn {
    pub id: u64,
    pub forbid_lob: bool,
    pub extension: bool,
    pub json: bool,
    pub generated: bool,
}

pub(crate) struct ShadowLayout {
    pub check_data_schema: bool,
    pub valid_data_schema: bool,
    pub heap: bool,
    pub global_unique: bool,
    pub unique: bool,
    pub partition: bool,
    pub subpartition: bool,
    pub shadow_id_base: u64,
}

pub(crate) trait ShadowWriter {
    type Error;

    fn load(&mut self, source: ShadowSource) -> Result<usize, Self::Error>;
    fn prepare_name(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn read(&mut self, slot: usize, dependency: bool) -> Option<ShadowColumn>;
    fn clone_column(&mut self) -> Result<(), Self::Error>;
    fn set_shadow_attributes(&mut self, id: u64) -> Result<(), Self::Error>;
    fn max_column_id(&self) -> u64;
    fn set_max_column_id(&mut self, id: u64);
    fn registered(&self) -> bool;
    fn append(&mut self, draft: bool, rowkey: bool) -> Result<(), Self::Error>;
    fn diagnose(&self, error: ShadowError) -> Self::Error;
}

fn load_partition_sources<W: ShadowWriter>(
    writer: &mut W, facts: &ShadowLayout,
) -> Result<usize, W::Error> {
    let mut count = 0;
    if facts.partition {
        count = writer.load(ShadowSource::Partition)?;
    }
    if facts.subpartition {
        count = writer.load(ShadowSource::Subpartition)?;
    }
    Ok(count)
}

fn advance_shadow_max_column_id<W: ShadowWriter>(writer: &mut W, id: u64) {
    if id > writer.max_column_id() {
        writer.set_max_column_id(id);
    }
}

pub(crate) fn assemble_unique_shadow_keys<W: ShadowWriter>(
    writer: &mut W, facts: ShadowLayout,
) -> Result<(), W::Error> {
    use ShadowError::*;
    if facts.check_data_schema && !facts.valid_data_schema {
        return Err(writer.diagnose(InvalidDataSchema));
    }
    if facts.heap && facts.global_unique {
        load_partition_sources(writer, &facts)?;
    }
    let count = writer.load(ShadowSource::BaseRowkey)?;
    for slot in 0..count {
        writer.prepare_name(slot)?;
        let column = writer.read(slot, false).ok_or_else(|| writer.diagnose(MissingColumn))?;
        if column.forbid_lob {
            return Err(writer.diagnose(WrongColumn));
        }
        writer.clone_column()?;
        let id = facts.shadow_id_base.wrapping_add(column.id);
        writer.set_shadow_attributes(id)?;
        advance_shadow_max_column_id(writer, id);
        writer.append(true, true)?;
    }
    Ok(())
}

pub(crate) fn assemble_heap_partition_keys<W: ShadowWriter>(
    writer: &mut W, facts: ShadowLayout,
) -> Result<(), W::Error> {
    use ShadowError::*;
    if !facts.heap {
        return Err(writer.diagnose(Unexpected));
    }
    let rowkey = !facts.unique;
    for slot in 0..load_partition_sources(writer, &facts)? {
        let column = writer.read(slot, false).ok_or_else(|| writer.diagnose(MissingColumn))?;
        if column.forbid_lob || column.extension {
            return Err(writer.diagnose(WrongColumn));
        }
        if column.json {
            return Err(writer.diagnose(Json));
        }
        writer.clone_column()?;
        advance_shadow_max_column_id(writer, column.id);
        writer.append(true, rowkey)?;
        if column.generated {
            for slot in 0..writer.load(ShadowSource::Dependencies)? {
                let dependency = writer.read(slot, true).ok_or_else(|| writer.diagnose(Unexpected))?;
                if !writer.registered() {
                    advance_shadow_max_column_id(writer, dependency.id);
                    writer.append(false, rowkey)?;
                }
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriteAction {
    InvalidColumn,
    DuplicateKey,
    MarkStoring,
    KeepExisting,
    Insert,
}

pub(crate) fn write_action(present: bool, registered: bool, key: bool, storing: bool) -> WriteAction {
    use WriteAction::*;
    match (present, registered, key, storing) {
        (false, _, _, _) => InvalidColumn,
        (true, false, _, _) => Insert,
        (true, true, true, _) => DuplicateKey,
        (true, true, false, true) => MarkStoring,
        (true, true, false, false) => KeepExisting,
    }
}

#[derive(Default)]
pub(crate) struct GeneratedColumnFacts {
    pub generated: bool,
    pub virtual_generated: bool,
    pub stored_generated: bool,
    pub fulltext: bool,
    pub vector: bool,
    pub spatial: bool,
    pub multivalue: bool,
    pub multivalue_array: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DefaultCleanup {
    Preserve,
    ClearVirtual,
    ClearStored,
    ClearValue,
}

pub(crate) fn default_cleanup(facts: &GeneratedColumnFacts) -> DefaultCleanup {
    use DefaultCleanup::*;
    if !facts.generated || facts.fulltext || facts.vector || facts.spatial || facts.multivalue || facts.multivalue_array {
        Preserve
    } else if facts.virtual_generated {
        ClearVirtual
    } else if facts.stored_generated {
        ClearStored
    } else {
        ClearValue
    }
}

pub(crate) struct ColumnWriteFacts {
    pub source: GeneratedColumnFacts,
    pub key: bool,
    pub rowkey: bool,
    pub hidden: bool,
    pub storing: bool,
    pub position: i64,
    pub fulltext_table: bool,
    pub multivalue_table: bool,
    pub vector_spiv_table: bool,
    pub word_segment: bool,
    pub length: i64,
    pub word_limit: i64,
}

pub(crate) struct ColumnWritePlan {
    pub cleanup: DefaultCleanup,
    pub rowkey_position: i64,
    pub index_position: i64,
    pub set_order: bool,
    pub set_hidden: bool,
    pub mark_storing: bool,
    pub copy_spatial_id: bool,
    pub normalize_auxiliary: bool,
    pub normalize_vector: bool,
    pub word_length: Option<i64>,
}

pub(crate) fn plan_column_write(facts: ColumnWriteFacts) -> ColumnWritePlan {
    let normalize_auxiliary = facts.fulltext_table || facts.multivalue_table || facts.vector_spiv_table;
    ColumnWritePlan {
        cleanup: default_cleanup(&facts.source),
        rowkey_position: if facts.rowkey { facts.position } else { 0 },
        index_position: if facts.key { facts.position } else { 0 },
        set_order: facts.rowkey || facts.key,
        set_hidden: facts.hidden,
        mark_storing: facts.storing,
        copy_spatial_id: facts.source.spatial,
        normalize_auxiliary,
        normalize_vector: facts.source.vector,
        word_length: (normalize_auxiliary && facts.word_segment).then_some(facts.length.min(facts.word_limit)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shadow_sources_keep_partition_order_and_skip_registered_dependencies() {
        #[derive(Debug, PartialEq, Eq)]
        enum ShadowEvent {
            Load(ShadowSource),
            Name(usize),
            Read(usize, bool),
            Clone,
            Stamp(u64),
            Max(u64),
            Append(bool, bool),
        }
        #[derive(Default)]
        struct Writer {
            events: Vec<ShadowEvent>,
            keys: usize,
            max: u64,
            registered: bool,
        }
        impl ShadowWriter for Writer {
            type Error = ShadowError;
            fn load(&mut self, source: ShadowSource) -> Result<usize, ShadowError> {
                self.events.push(ShadowEvent::Load(source));
                if source == ShadowSource::Dependencies {
                    Ok(2)
                } else {
                    self.keys += 1;
                    Ok(self.keys)
                }
            }
            fn prepare_name(&mut self, slot: usize) -> Result<(), ShadowError> {
                self.events.push(ShadowEvent::Name(slot));
                Ok(())
            }
            fn read(&mut self, slot: usize, dependency: bool) -> Option<ShadowColumn> {
                self.events.push(ShadowEvent::Read(slot, dependency));
                self.registered = dependency && slot == 0;
                Some(ShadowColumn {
                    id: if dependency { 20 + slot as u64 } else { 5 + slot as u64 },
                    forbid_lob: false, extension: false, json: false,
                    generated: !dependency && slot == 0,
                })
            }
            fn clone_column(&mut self) -> Result<(), ShadowError> {
                self.events.push(ShadowEvent::Clone);
                Ok(())
            }
            fn set_shadow_attributes(&mut self, id: u64) -> Result<(), ShadowError> {
                self.events.push(ShadowEvent::Stamp(id));
                Ok(())
            }
            fn max_column_id(&self) -> u64 { self.max }
            fn set_max_column_id(&mut self, id: u64) {
                self.max = id;
                self.events.push(ShadowEvent::Max(id));
            }
            fn registered(&self) -> bool { self.registered }
            fn append(&mut self, draft: bool, rowkey: bool) -> Result<(), ShadowError> {
                self.events.push(ShadowEvent::Append(draft, rowkey));
                Ok(())
            }
            fn diagnose(&self, error: ShadowError) -> ShadowError { error }
        }

        fn layout() -> ShadowLayout {
            ShadowLayout {
                check_data_schema: true, valid_data_schema: true,
                heap: true, global_unique: true, unique: true,
                partition: true, subpartition: true, shadow_id_base: 100,
            }
        }

        use ShadowEvent::*;
        use ShadowSource::*;
        let mut writer = Writer::default();
        assemble_unique_shadow_keys(&mut writer, layout()).unwrap();
        assert_eq!(writer.events, [
            Load(Partition), Load(Subpartition), Load(BaseRowkey),
            Name(0), Read(0, false), Clone, Stamp(105), Max(105), Append(true, true),
            Name(1), Read(1, false), Clone, Stamp(106), Max(106), Append(true, true),
            Name(2), Read(2, false), Clone, Stamp(107), Max(107), Append(true, true),
        ]);

        let mut writer = Writer::default();
        assemble_heap_partition_keys(&mut writer, layout()).unwrap();
        assert_eq!(writer.events, [
            Load(Partition), Load(Subpartition),
            Read(0, false), Clone, Max(5), Append(true, false),
            Load(Dependencies), Read(0, true), Read(1, true), Max(21), Append(false, false),
            Read(1, false), Clone, Append(true, false),
        ]);
    }

    #[test]
    fn registered_index_key_is_rejected_before_storing_can_mark_it() {
        use WriteAction::*;
        assert_eq!(write_action(false, true, true, true), InvalidColumn);
        assert_eq!(write_action(true, true, true, true), DuplicateKey);
        assert_eq!(write_action(true, true, false, true), MarkStoring);
        assert_eq!(write_action(true, true, false, false), KeepExisting);
        assert_eq!(write_action(true, false, true, true), Insert);
    }

    #[test]
    fn copy_clears_ordinary_defaults_and_preserves_special_generated_defaults() {
        let mut facts = ColumnWriteFacts {
            source: GeneratedColumnFacts { generated: true, stored_generated: true, ..Default::default() },
            key: true,
            rowkey: false,
            hidden: true,
            storing: false,
            position: 3,
            fulltext_table: false,
            multivalue_table: false,
            vector_spiv_table: false,
            word_segment: true,
            length: 120,
            word_limit: 100,
        };
        assert_eq!(default_cleanup(&facts.source), DefaultCleanup::ClearStored);
        facts.source.vector = true;
        facts.fulltext_table = true;
        let plan = plan_column_write(facts);
        assert_eq!(plan.cleanup, DefaultCleanup::Preserve);
        assert_eq!(plan.rowkey_position, 0);
        assert_eq!(plan.index_position, 3);
        assert!(plan.set_order && plan.set_hidden);
        assert!(plan.normalize_auxiliary && plan.normalize_vector);
        assert_eq!(plan.word_length, Some(100));
    }

    #[derive(Debug, PartialEq, Eq)]
    enum Event {
        Column(Role, bool),
        Step(Finalize),
    }

    #[derive(Default)]
    struct Writer {
        events: Vec<Event>,
        json_storing: bool,
    }

    impl ColumnWriter for Writer {
        type Error = Diagnostic;

        fn read(&mut self, role: Role, _: usize) -> Result<Option<Column>, Self::Error> {
            Ok(Some(Column {
                forbid_lob: false,
                functional: false,
                extension: false,
                json: self.json_storing && role == Role::Storing,
                collection: false,
                geometry: false,
            }))
        }

        fn append(&mut self, role: Role, rowkey: bool) -> Result<(), Self::Error> {
            self.events.push(Event::Column(role, rowkey));
            Ok(())
        }

        fn finalize(&mut self, step: Finalize) -> Result<(), Self::Error> {
            self.events.push(Event::Step(step));
            Ok(())
        }

        fn diagnose(&self, _: Role, diagnostic: Diagnostic) -> Self::Error {
            diagnostic
        }
    }

    #[test]
    fn unique_shadow_keys_precede_base_rowkeys_and_storing_columns() {
        use Event::{Column, Step};
        use Finalize::*;
        use Role::*;
        let mut writer = Writer::default();
        assemble(&mut writer, OrdinaryLayout {
            unique: true, heap: false, global: true,
            key_count: 1, base_rowkey_count: 1, storing_count: 1, hidden_storing_count: 1,
        }).unwrap();
        assert_eq!(writer.events, [
            Column(Key, true), Step(RecordKeyCounts), Step(AppendShadowPrimaryKeys),
            Column(BaseRowkey, false), Column(Storing, false), Column(HiddenStoring, false),
            Step(SortById),
        ]);
    }

    #[test]
    fn heap_global_keys_are_applied_before_a_storing_column_error() {
        use Event::{Column, Step};
        use Finalize::*;
        use Role::*;
        let mut writer = Writer { json_storing: true, ..Default::default() };
        assert_eq!(assemble(&mut writer, OrdinaryLayout {
            unique: false, heap: true, global: true,
            key_count: 1, base_rowkey_count: 1, storing_count: 1, hidden_storing_count: 1,
        }), Err(Diagnostic::Json));
        assert_eq!(writer.events, [
            Column(Key, true), Step(RecordKeyCounts), Column(BaseRowkey, true),
            Step(RecordRowkeyCount), Step(AppendHeapPartitionKeys),
        ]);
    }
}
