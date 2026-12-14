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

pub(crate) enum ColumnDefault {
    Declared,
    TypeValue,
    Missing,
}

pub(crate) enum TimestampDefault {
    Declared,
    Zero,
    Null,
}

pub(crate) fn timestamp_default(current_timestamp: bool, required: bool) -> TimestampDefault {
    match (current_timestamp, required) {
        (false, _) => TimestampDefault::Declared,
        (true, true) => TimestampDefault::Zero,
        (true, false) => TimestampDefault::Null,
    }
}

pub(crate) fn column_default(
    auto_increment: bool, timestamp: bool, enum_type: bool, required: bool, default_is_null: bool,
) -> ColumnDefault {
    if auto_increment || timestamp {
        ColumnDefault::TypeValue
    } else if required && default_is_null && !enum_type {
        ColumnDefault::Missing
    } else {
        ColumnDefault::Declared
    }
}

pub(crate) fn assignment_default(
    auto_increment: bool, timestamp: bool, has_expression: bool,
    enum_type: bool, required: bool, default_is_null: bool, strict: bool,
) -> ColumnDefault {
    if !auto_increment && (timestamp || has_expression || strict || (enum_type && required && default_is_null)) {
        ColumnDefault::Declared
    } else {
        ColumnDefault::TypeValue
    }
}

pub(crate) enum InsertColumnReferenceDefault {
    Declared,
    TypeValue,
    Timestamp,
    Generated,
}

pub(crate) fn insert_column_reference_default(
    generated: bool, timestamp: bool, auto_increment: bool, required: bool,
) -> InsertColumnReferenceDefault {
    if generated {
        InsertColumnReferenceDefault::Generated
    } else if timestamp {
        InsertColumnReferenceDefault::Timestamp
    } else if auto_increment || required {
        InsertColumnReferenceDefault::TypeValue
    } else {
        InsertColumnReferenceDefault::Declared
    }
}

pub(crate) struct InsertDefaultColumn {
    pub(crate) generated: bool,
    pub(crate) required: bool,
    pub(crate) auto_increment: bool,
    pub(crate) hidden_increment: bool,
    pub(crate) has_value: bool,
    pub(crate) enum_type: Option<bool>,
}

pub(crate) enum OmittedInsertDefault {
    Declared,
    Generated,
    TypeValue,
    WarnAndUseTypeValue,
    Missing,
    MissingType,
}

pub(crate) fn omitted_insert_default(
    column: InsertDefaultColumn, ddl: bool, strict: bool, ignore: bool,
) -> OmittedInsertDefault {
    if column.generated {
        OmittedInsertDefault::Generated
    } else if !column.required || column.auto_increment || column.hidden_increment || column.has_value {
        OmittedInsertDefault::Declared
    } else {
        match column.enum_type {
            None => OmittedInsertDefault::MissingType,
            Some(true) => OmittedInsertDefault::Declared,
            Some(false) if ddl => OmittedInsertDefault::TypeValue,
            Some(false) if strict && !ignore => OmittedInsertDefault::Missing,
            Some(false) => OmittedInsertDefault::WarnAndUseTypeValue,
        }
    }
}
