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

/// Neither a column default nor a partition bound can read a source row.
#[derive(Clone, Copy)]
pub(crate) enum ScalarUse {
    Default,
    PartitionBound,
}

pub(super) fn bind_expression(
    node: &parser::Node,
    context: crate::BindingContext<'_>,
    catalog: &(impl crate::CatalogSnapshot + crate::ParameterFacts),
    usage: ScalarUse,
) -> error::Result<query::Expr> {
    use sql_error::{Diagnostic, SqlState};
    let mut source = node;
    while source.kind() == parser::NodeKind::Parenthesized {
        source = parser::expression::parenthesized_expression(source);
    }
    let (singular, plural, reference) = match usage {
        ScalarUse::Default => ("DEFAULT expression", "DEFAULT expressions", "DEFAULT expression"),
        ScalarUse::PartitionBound => ("partition bound", "partition bound", "partition bound expression"),
    };
    let fail = |state, message: String| {
        error::Error::from(Diagnostic::error(state, message).at_offset(source.span().start))
    };
    if source.scalar_query().is_some() || source.exists_query().is_some() {
        return Err(Diagnostic::error(
            SqlState::FEATURE_NOT_SUPPORTED, format!("cannot use subquery in {singular}"),
        ).at_offset(node.span().start).into());
    }
    if crate::aggregate::AggregateInput::read(source, context, 0).is_some() {
        // PostgreSQL reports illegal argument references before the aggregate.
        for argument in source.aggregate_call().1 {
            if argument.kind() != parser::NodeKind::Star {
                bind_expression(argument, context, catalog, usage)?;
            }
        }
        return Err(fail(SqlState::GROUPING_ERROR,
            format!("aggregate functions are not allowed in {plural}")));
    }
    let value = crate::bind_schema_expression(source, &[], context, catalog).map_err(|error| {
        if error.downcast_ref::<Diagnostic>().is_some_and(|d| matches!(
            d.state, SqlState::UNDEFINED_COLUMN | SqlState::UNDEFINED_TABLE
        )) {
            fail(SqlState::FEATURE_NOT_SUPPORTED,
                format!("cannot use column reference in {reference}"))
        } else {
            error
        }
    })?;
    if value.contains_set_returning_call() {
        return Err(fail(SqlState::FEATURE_NOT_SUPPORTED,
            format!("set-returning functions are not allowed in {plural}")));
    }
    Ok(value)
}
