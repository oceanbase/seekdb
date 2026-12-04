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

#[cfg(test)]
mod tests {
    use super::*;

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
