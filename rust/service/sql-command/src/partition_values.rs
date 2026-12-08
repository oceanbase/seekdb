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

use sql_parser::{Node, NodeKind};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Family {
    Hash,
    Key,
    Range,
    List,
    RangeColumns,
    ListColumns,
    Other,
}

#[derive(Clone, Copy)]
pub(crate) enum ColumnType {
    Signed,
    Unsigned,
    Year,
    Bit,
    String,
    HexString,
    DateTime,
    DateOrTime,
    Timestamp,
    Approximate,
    Number,
    UnsignedNumber,
    Decimal,
    MediumText,
    Text,
    Json,
    Collection,
    Other,
}

impl ColumnType {
    pub(crate) fn requires_range_columns(self) -> bool {
        use ColumnType::*;
        matches!(
            self,
            String
                | HexString
                | DateTime
                | DateOrTime
                | Timestamp
                | Approximate
                | Number
                | UnsignedNumber
                | Decimal
        )
    }

    pub(crate) fn allowed_as_key(self, family: Family, logical_string: bool) -> bool {
        use ColumnType::*;
        match family {
            Family::Key => logical_string || !matches!(self, MediumText | Text | Json | Collection),
            Family::Hash | Family::Range | Family::List => {
                matches!(self, Signed | Unsigned | Year | Bit)
            }
            Family::RangeColumns => {
                logical_string
                    || matches!(self, Signed | Unsigned | Year)
                    || self.requires_range_columns()
            }
            Family::ListColumns => {
                logical_string
                    || matches!(
                        self,
                        Signed | Unsigned | Year | String | HexString | DateTime | DateOrTime
                    )
            }
            Family::Other => false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ValueClass {
    Signed,
    Unsigned,
    Approximate,
    Number,
    Decimal,
    String,
    Null,
    Other,
}

pub(crate) struct ValueType {
    pub class: ValueClass,
    pub calendar_or_time: bool,
    pub same_type: bool,
    pub constant: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum TypeAction {
    Accept,
    CastUnsigned,
    IntegerRequired,
    UnsupportedKey,
    WrongValue,
    Unexpected,
}

pub(crate) fn value_type_action(
    family: Family,
    key: Option<ColumnType>,
    value: ValueType,
) -> TypeAction {
    use ColumnType as Column;
    use TypeAction::*;
    use ValueClass as Class;

    match family {
        Family::Range | Family::List => {
            return if matches!(value.class, Class::Signed | Class::Unsigned)
                || (family == Family::List && value.class == Class::Null)
            {
                Accept
            } else {
                IntegerRequired
            };
        }
        Family::Hash | Family::Key | Family::Other => return Unexpected,
        Family::RangeColumns | Family::ListColumns => (),
    }
    let Some(key) = key else {
        return Unexpected;
    };
    let expected = match key {
        Column::Signed | Column::Year => Class::Signed,
        Column::Unsigned => Class::Unsigned,
        Column::Number | Column::UnsignedNumber | Column::Decimal
            if family == Family::RangeColumns =>
        {
            Class::Decimal
        }
        Column::String
        | Column::DateOrTime
        | Column::DateTime
        | Column::Timestamp
        | Column::Approximate
        | Column::Number
        | Column::UnsignedNumber
        | Column::Decimal
        | Column::MediumText => Class::String,
        _ => return UnsupportedKey,
    };
    if value.class == expected || (family == Family::ListColumns && value.class == Class::Null) {
        return Accept;
    }
    if expected == Class::Unsigned
        && value.constant
        && matches!(value.class, Class::Signed | Class::Number)
    {
        return CastUnsigned;
    }
    let compatible = match key {
        Column::Approximate | Column::UnsignedNumber | Column::Decimal => matches!(
            value.class,
            Class::Signed
                | Class::Unsigned
                | Class::Approximate
                | Class::Number
                | Class::Decimal
                | Class::String
        ),
        Column::DateTime | Column::Timestamp => value.same_type || value.calendar_or_time,
        _ => value.same_type,
    };
    if compatible {
        Accept
    } else {
        WrongValue
    }
}

pub(crate) struct ResolvedExpressionFacts {
    pub references: usize,
    pub has_subquery: bool,
    pub has_udf: bool,
    pub has_in_list: bool,
    pub has_fulltext: bool,
}

pub(crate) struct ScalarReferenceFacts {
    pub system_function: bool,
    pub has_table: bool,
    pub has_column: bool,
    pub has_access: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ScalarReferenceError {
    UnknownTable,
    UnknownColumn,
    UnknownFunction,
    MissingName,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ScalarExpressionError<E> {
    Engine(E),
    Subquery,
    Reference(usize, ScalarReferenceError),
    Udf,
    InList,
    Fulltext,
}

pub(crate) trait ScalarExpressionBinder {
    type Error;

    fn reference(&self, slot: usize) -> ScalarReferenceFacts;
    fn replace_system_function(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn formalize(&mut self) -> Result<(), Self::Error>;
    fn validate_functions(&mut self) -> Result<(), Self::Error>;
    fn validate_type(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn bind_scalar_expression<B: ScalarExpressionBinder>(
    binder: &mut B,
    facts: &ResolvedExpressionFacts,
) -> Result<(), ScalarExpressionError<B::Error>> {
    use ScalarExpressionError::{Engine, Fulltext, InList, Reference, Subquery, Udf};
    use ScalarReferenceError::{MissingName, UnknownColumn, UnknownFunction, UnknownTable};

    if facts.has_subquery {
        return Err(Subquery);
    }
    for slot in 0..facts.references {
        let name = binder.reference(slot);
        if name.system_function {
            binder.replace_system_function(slot).map_err(Engine)?;
        } else {
            let error = match (name.has_table, name.has_column, name.has_access) {
                (true, true, _) => UnknownTable,
                (_, true, _) => UnknownColumn,
                (_, false, true) => UnknownFunction,
                _ => MissingName,
            };
            return Err(Reference(slot, error));
        }
    }
    if facts.has_udf {
        return Err(Udf);
    }
    if facts.has_in_list {
        return Err(InList);
    }
    if facts.has_fulltext {
        return Err(Fulltext);
    }
    binder.formalize().map_err(Engine)?;
    binder.validate_functions().map_err(Engine)?;
    binder.validate_type().map_err(Engine)
}

enum Value<'a> {
    Scalar { expression: &'a Node, key: usize },
    Maximum,
}

#[derive(Debug, PartialEq, Eq)]
enum ValueError {
    RangeWidth,
    NullRange,
    RangeRow,
    ListShape,
}

#[derive(Default)]
struct Plan<'a> {
    values: Vec<Value<'a>>,
    group_ends: Vec<usize>,
    list_group_count: usize,
    default_list: bool,
    // Apply successful groups before returning a shape error. The scalar
    // binder may report an earlier error in one of those groups.
    error: Option<ValueError>,
}

impl<'a> Plan<'a> {
    fn range(values: &'a [Node], key_count: usize) -> Self {
        if values.len() != key_count {
            return Self {
                error: Some(ValueError::RangeWidth),
                ..Self::default()
            };
        }
        let mut plan = Self {
            values: Vec::with_capacity(values.len()),
            ..Self::default()
        };
        for (key, expression) in values.iter().enumerate() {
            let value = match expression.partition_value().expression.kind() {
                NodeKind::Null => {
                    plan.error = Some(ValueError::NullRange);
                    break;
                }
                NodeKind::ExprList => {
                    plan.error = Some(ValueError::RangeRow);
                    break;
                }
                NodeKind::MaxValue => Value::Maximum,
                _ => Value::Scalar { expression, key },
            };
            plan.values.push(value);
        }
        plan
    }

    fn list(values: &'a [Node], default_list: bool, key_count: usize) -> Self {
        if default_list {
            return Self {
                default_list: true,
                ..Self::default()
            };
        }
        let is_tuple =
            |value: &Node| value.partition_value().expression.kind() == NodeKind::ExprList;
        let tuples = values.first().is_some_and(is_tuple);
        if !tuples && key_count > 1 {
            if values.len() != key_count {
                return Self {
                    error: Some(ValueError::ListShape),
                    ..Self::default()
                };
            }
            return Self {
                values: bindings(values).collect(),
                group_ends: vec![values.len()],
                list_group_count: 1,
                ..Self::default()
            };
        }

        let mut plan = Self {
            list_group_count: values.len(),
            ..Self::default()
        };
        for value in values {
            let value = value.partition_value();
            if (value.expression.kind() == NodeKind::ExprList) != tuples {
                plan.error = Some(ValueError::ListShape);
                break;
            }
            match value.row {
                Some(row) if row.len() == key_count => plan.values.extend(bindings(row)),
                Some(_) => {
                    plan.error = Some(ValueError::ListShape);
                    break;
                }
                None => plan.values.push(Value::Scalar {
                    expression: value.expression,
                    key: 0,
                }),
            };
            plan.group_ends.push(plan.values.len());
        }
        plan
    }
}

fn bindings(values: &[Node]) -> impl Iterator<Item = Value<'_>> {
    values
        .iter()
        .enumerate()
        .map(|(key, expression)| Value::Scalar { expression, key })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ElementFamily {
    Hash,
    Range,
    List,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ElementTarget {
    Parent,
    ParentWithTemplate,
    Template,
    IndividualChild,
}

pub(crate) struct Element<'a> {
    pub family: ElementFamily,
    pub values: &'a [Node],
    pub default_value: bool,
    pub has_children: bool,
}

impl<'a> Element<'a> {
    fn plan(&self, key_count: usize) -> Plan<'a> {
        if self.family == ElementFamily::Range {
            Plan::range(self.values, key_count)
        } else {
            Plan::list(self.values, self.default_value, key_count)
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ElementBindingError<E> {
    Write(E),
    RangeWidth,
    NullRange,
    RangeRow,
    ListShape,
    TemplateWithChildren,
    HashTemplateWithChildren,
}

pub(crate) trait ElementWriter {
    type Error;

    fn name(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn scalar(&mut self, expression: &Node, key: usize) -> Result<(), Self::Error>;
    fn maximum(&mut self) -> Result<(), Self::Error>;
    fn begin_row(&mut self) -> Result<(), Self::Error>;
    fn reserve_row(&mut self, capacity: usize) -> Result<(), Self::Error>;
    fn append_row_group(&mut self) -> Result<(), Self::Error>;
    fn finish_row(&mut self) -> Result<(), Self::Error>;
    fn append(&mut self, ordinal: Option<usize>) -> Result<(), Self::Error>;
    fn children(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn finish(&mut self, count: usize);
}

fn write_values<W: ElementWriter>(writer: &mut W, values: &[Value<'_>]) -> Result<(), W::Error> {
    for value in values {
        match value {
            Value::Scalar { expression, key } => writer.scalar(expression, *key)?,
            Value::Maximum => writer.maximum()?,
        }
    }
    Ok(())
}

impl<E> From<ValueError> for ElementBindingError<E> {
    fn from(error: ValueError) -> Self {
        match error {
            ValueError::RangeWidth => Self::RangeWidth,
            ValueError::NullRange => Self::NullRange,
            ValueError::RangeRow => Self::RangeRow,
            ValueError::ListShape => Self::ListShape,
        }
    }
}

fn apply_list<W: ElementWriter>(
    writer: &mut W,
    plan: Plan<'_>,
) -> Result<(), ElementBindingError<W::Error>> {
    use ElementBindingError::Write;

    writer.begin_row().map_err(Write)?;
    if plan.default_list {
        writer.maximum().map_err(Write)?;
    } else {
        let mut start = 0;
        for (group, end) in plan.group_ends.into_iter().enumerate() {
            write_values(writer, &plan.values[start..end]).map_err(Write)?;
            if group == 0 {
                writer.reserve_row(plan.list_group_count * (end - start)).map_err(Write)?;
            }
            writer.append_row_group().map_err(Write)?;
            start = end;
        }
        if let Some(error) = plan.error {
            return Err(error.into());
        }
    }
    writer.finish_row().map_err(Write)
}

pub(crate) fn bind_elements<'a, W: ElementWriter>(
    writer: &mut W,
    elements: impl ExactSizeIterator<Item = Element<'a>>,
    family: ElementFamily,
    target: ElementTarget,
    key_count: usize,
) -> Result<(), ElementBindingError<W::Error>> {
    use ElementBindingError::{HashTemplateWithChildren, RangeWidth, TemplateWithChildren, Write};

    let count = elements.len();
    for (slot, element) in elements.enumerate() {
        let range_plan = if family == ElementFamily::Range {
            let plan = element.plan(key_count);
            if matches!(plan.error, Some(ValueError::RangeWidth)) {
                return Err(RangeWidth);
            }
            Some(plan)
        } else {
            None
        };
        writer.name(slot).map_err(Write)?;
        if let Some(plan) = range_plan {
            write_values(writer, &plan.values).map_err(Write)?;
            if let Some(error) = plan.error {
                return Err(error.into());
            }
        } else if family == ElementFamily::List {
            apply_list(writer, element.plan(key_count))?;
        }
        writer.append((family == ElementFamily::Hash).then_some(slot)).map_err(Write)?;
        if target == ElementTarget::Parent {
            writer.children(slot).map_err(Write)?;
        } else if target == ElementTarget::ParentWithTemplate && element.has_children {
            return Err(if family == ElementFamily::Hash { HashTemplateWithChildren } else { TemplateWithChildren });
        }
    }
    writer.finish(count);
    Ok(())
}

#[derive(Clone, Copy)]
pub(crate) enum DefaultElementKind {
    Hash,
    Range { width: i64 },
    List,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DefaultElementError<E> {
    Name(crate::partition_names::HashNameError),
    Write(E),
}

pub(crate) trait DefaultElementWriter {
    type Error;

    fn set_count(&mut self, count: i64);
    fn append_hash(&mut self, ordinal: i64, name: &[u8]) -> Result<(), Self::Error>;
    fn begin_value(&mut self, list: bool) -> Result<(), Self::Error>;
    fn append_maximum(&mut self) -> Result<(), Self::Error>;
    fn append_value(&mut self, ordinal: i64) -> Result<(), Self::Error>;
}

pub(crate) fn generate_default_elements<W: DefaultElementWriter>(
    writer: &mut W,
    kind: DefaultElementKind,
    target: ElementTarget,
    count: i64,
    parent_name: &[u8],
    name_buffer: &mut [u8],
) -> Result<(), DefaultElementError<W::Error>> {
    use DefaultElementError::{Name, Write};
    use DefaultElementKind::{Hash, List, Range};

    writer.set_count(count);
    match kind {
        Hash => {
            let parent = (target == ElementTarget::IndividualChild).then_some(parent_name);
            for ordinal in 0..count {
                let size = crate::partition_names::write_hash_name(ordinal, false, parent, name_buffer).map_err(Name)?;
                writer.append_hash(ordinal, &name_buffer[..size]).map_err(Write)?;
            }
        }
        Range { .. } | List if target == ElementTarget::Template => {}
        Range { .. } | List => {
            let (list, width) = match kind {
                Range { width } => (false, width),
                _ => (true, 1),
            };
            for ordinal in 0..count {
                writer.begin_value(list).map_err(Write)?;
                for _ in 0..width {
                    writer.append_maximum().map_err(Write)?;
                }
                writer.append_value(ordinal).map_err(Write)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_partition_elements_keep_count_order_names_and_bound_values() {
        use DefaultElementKind::{Hash, List, Range};
        use ElementTarget::{IndividualChild, Template};

        #[derive(Debug, PartialEq, Eq)]
        enum Step {
            Count(i64),
            Hash(i64, Vec<u8>),
            Begin(bool),
            Maximum,
            Value(i64),
        }

        #[derive(Default)]
        struct Writer(Vec<Step>);

        impl DefaultElementWriter for Writer {
            type Error = ();

            fn set_count(&mut self, count: i64) {
                self.0.push(Step::Count(count));
            }

            fn append_hash(&mut self, ordinal: i64, name: &[u8]) -> Result<(), ()> {
                self.0.push(Step::Hash(ordinal, name.to_vec()));
                Ok(())
            }

            fn begin_value(&mut self, list: bool) -> Result<(), ()> {
                self.0.push(Step::Begin(list));
                Ok(())
            }

            fn append_maximum(&mut self) -> Result<(), ()> {
                self.0.push(Step::Maximum);
                Ok(())
            }

            fn append_value(&mut self, ordinal: i64) -> Result<(), ()> {
                self.0.push(Step::Value(ordinal));
                Ok(())
            }
        }

        let mut buffer = [0; 5];
        let mut writer = Writer::default();
        assert_eq!(generate_default_elements(&mut writer, Hash, IndividualChild, 2, b"p", &mut buffer), Ok(()));
        assert_eq!(writer.0, [Step::Count(2), Step::Hash(0, b"psp0".to_vec()), Step::Hash(1, b"psp1".to_vec())]);

        writer.0.clear();
        assert_eq!(
            generate_default_elements(&mut writer, Hash, IndividualChild, 1, b"pp", &mut buffer),
            Err(DefaultElementError::Name(crate::partition_names::HashNameError::BufferTooSmall)),
        );
        assert_eq!(writer.0, [Step::Count(1)]);

        writer.0.clear();
        assert_eq!(generate_default_elements(&mut writer, Range { width: 2 }, IndividualChild, 1, b"", &mut buffer), Ok(()));
        assert_eq!(writer.0, [Step::Count(1), Step::Begin(false), Step::Maximum, Step::Maximum, Step::Value(0)]);

        writer.0.clear();
        assert_eq!(generate_default_elements(&mut writer, List, IndividualChild, 1, b"", &mut buffer), Ok(()));
        assert_eq!(writer.0, [Step::Count(1), Step::Begin(true), Step::Maximum, Step::Value(0)]);
        writer.0.clear();
        assert_eq!(generate_default_elements(&mut writer, List, Template, 1, b"", &mut buffer), Ok(()));
        assert_eq!(writer.0, [Step::Count(1)]);
    }
    #[test]
    fn partition_elements_preserve_width_diagnostics_and_hash_ordinals() {
        use ElementBindingError::*;
        use ElementFamily::{Hash, List, Range};
        use ElementTarget::{Parent, ParentWithTemplate};

        #[derive(Debug, PartialEq, Eq)]
        enum Step {
            Name(usize),
            Scalar(usize),
            Maximum,
            BeginRow,
            ReserveRow(usize),
            AppendRowGroup,
            FinishRow,
            Append(Option<usize>),
            Children(usize),
            Finish(usize),
        }

        #[derive(Default)]
        struct Writer {
            fail_name: bool,
            fail_scalar: bool,
            steps: Vec<Step>,
        }

        impl ElementWriter for Writer {
            type Error = ();

            fn name(&mut self, slot: usize) -> Result<(), ()> {
                self.steps.push(Step::Name(slot));
                if self.fail_name { Err(()) } else { Ok(()) }
            }

            fn scalar(&mut self, _: &Node, key: usize) -> Result<(), ()> {
                self.steps.push(Step::Scalar(key));
                if self.fail_scalar { Err(()) } else { Ok(()) }
            }

            fn maximum(&mut self) -> Result<(), ()> {
                self.steps.push(Step::Maximum);
                Ok(())
            }

            fn begin_row(&mut self) -> Result<(), ()> {
                self.steps.push(Step::BeginRow);
                Ok(())
            }

            fn reserve_row(&mut self, capacity: usize) -> Result<(), ()> {
                self.steps.push(Step::ReserveRow(capacity));
                Ok(())
            }

            fn append_row_group(&mut self) -> Result<(), ()> {
                self.steps.push(Step::AppendRowGroup);
                Ok(())
            }

            fn finish_row(&mut self) -> Result<(), ()> {
                self.steps.push(Step::FinishRow);
                Ok(())
            }

            fn append(&mut self, ordinal: Option<usize>) -> Result<(), ()> {
                self.steps.push(Step::Append(ordinal));
                Ok(())
            }

            fn children(&mut self, slot: usize) -> Result<(), ()> {
                self.steps.push(Step::Children(slot));
                Ok(())
            }

            fn finish(&mut self, count: usize) {
                self.steps.push(Step::Finish(count));
            }
        }

        let element = |family, has_children| Element { family, values: &[], default_value: false, has_children };
        let mut writer = Writer { fail_name: true, ..Writer::default() };
        assert_eq!(bind_elements(&mut writer, [element(Range, false)].into_iter(), Range, Parent, 2), Err(RangeWidth));
        assert!(writer.steps.is_empty());
        assert_eq!(bind_elements(&mut writer, [element(List, false)].into_iter(), List, Parent, 2), Err(Write(())));
        assert_eq!(writer.steps, [Step::Name(0)]);

        let mut writer = Writer::default();
        assert_eq!(
            bind_elements(&mut writer, [element(Hash, true)].into_iter(), Hash, ParentWithTemplate, 0),
            Err(HashTemplateWithChildren),
        );
        assert_eq!(writer.steps, [Step::Name(0), Step::Append(Some(0))]);
        writer.steps.clear();
        assert_eq!(bind_elements(&mut writer, [element(Hash, true)].into_iter(), Hash, Parent, 0), Ok(()));
        assert_eq!(writer.steps, [Step::Name(0), Step::Append(Some(0)), Step::Children(0), Step::Finish(1)]);

        let parsed = parse(
            b"CREATE TABLE t (a INT, b INT) PARTITION BY LIST COLUMNS(a,b) (PARTITION p VALUES IN ((missing, 2), 3))",
            SqlMode::default(),
            ParseMode::Sql,
            StackBounds { low: 0, high: usize::MAX },
        )
        .unwrap_or_else(|_| panic!("test SQL must parse"));
        let table = parsed.root().create_table().unwrap();
        let partition = table.partition.unwrap().partition().unwrap();
        let syntax = partition.elements[0].partition_element().unwrap();
        let elements = || [Element { values: syntax.values, ..element(List, false) }].into_iter();
        writer.steps.clear();
        writer.fail_scalar = true;
        assert_eq!(bind_elements(&mut writer, elements(), List, Parent, 2), Err(Write(())));
        assert_eq!(writer.steps, [Step::Name(0), Step::BeginRow, Step::Scalar(0)]);
        writer.steps.clear();
        writer.fail_scalar = false;
        assert_eq!(bind_elements(&mut writer, elements(), List, Parent, 2), Err(ListShape));
        assert_eq!(writer.steps, [
            Step::Name(0), Step::BeginRow, Step::Scalar(0), Step::Scalar(1),
            Step::ReserveRow(4), Step::AppendRowGroup,
        ]);
    }
    use sql_parser::{parse, ParseMode, SqlMode, StackBounds};

    #[test]
    fn range_key_rewrite_requires_columns_for_nonintegral_range_types() {
        assert!(ColumnType::Timestamp.requires_range_columns());
        assert!(ColumnType::HexString.requires_range_columns());
        assert!(ColumnType::Decimal.requires_range_columns());
        assert!(!ColumnType::Signed.requires_range_columns());
        assert!(!ColumnType::Year.requires_range_columns());
        assert!(!ColumnType::MediumText.requires_range_columns());
    }

    #[test]
    fn casts_unsigned_partition_limits_only_for_supported_constant_classes() {
        let signed = ValueType {
            class: ValueClass::Signed,
            calendar_or_time: false,
            same_type: false,
            constant: false,
        };
        let key = Some(ColumnType::Unsigned);
        assert_eq!(
            value_type_action(
                Family::RangeColumns,
                key,
                ValueType {
                    constant: true,
                    ..signed
                }
            ),
            TypeAction::CastUnsigned
        );
        assert_eq!(
            value_type_action(
                Family::RangeColumns,
                key,
                ValueType {
                    class: ValueClass::Decimal,
                    constant: true,
                    ..signed
                }
            ),
            TypeAction::WrongValue
        );
        assert_eq!(
            value_type_action(Family::RangeColumns, key, signed),
            TypeAction::WrongValue
        );
    }

    #[test]
    fn keeps_bindable_values_before_a_later_shape_error() {
        let parsed = parse(
            b"CREATE TABLE t (a INT, b INT) PARTITION BY LIST COLUMNS(a,b) (PARTITION p VALUES IN ((missing, 2), 3))",
            SqlMode::default(),
            ParseMode::Sql,
            StackBounds { low: 0, high: usize::MAX },
        )
        .unwrap_or_else(|_| panic!("test SQL must parse"));
        let table = parsed.root().create_table().unwrap();
        let partition = table.partition.unwrap().partition().unwrap();
        let element = partition.elements[0].partition_element().unwrap();
        let plan = Plan::list(element.values, element.default_value, 2);
        assert_eq!(plan.error, Some(ValueError::ListShape));
        assert_eq!(plan.group_ends, [2]);
        assert!(
            matches!(plan.values[0], Value::Scalar { expression, key: 0 } if expression.kind() == NodeKind::Column)
        );
        assert!(matches!(plan.values[1], Value::Scalar { key: 1, .. }));
    }

    #[test]
    fn scalar_binding_keeps_subquery_and_reference_diagnostics_in_order() {
        use ScalarExpressionError::{Engine, Reference, Subquery, Udf};
        use ScalarReferenceError::UnknownTable;

        #[derive(Default)]
        struct Binder {
            replaced: Vec<usize>,
            checked: Vec<&'static str>,
            reject_functions: bool,
        }

        impl ScalarExpressionBinder for Binder {
            type Error = &'static str;

            fn reference(&self, slot: usize) -> ScalarReferenceFacts {
                ScalarReferenceFacts {
                    system_function: slot == 0,
                    has_table: slot == 1,
                    has_column: slot == 1,
                    has_access: true,
                }
            }

            fn replace_system_function(&mut self, slot: usize) -> Result<(), Self::Error> {
                self.replaced.push(slot);
                Ok(())
            }

            fn formalize(&mut self) -> Result<(), Self::Error> {
                self.checked.push("formalize");
                Ok(())
            }

            fn validate_functions(&mut self) -> Result<(), Self::Error> {
                self.checked.push("functions");
                if self.reject_functions { Err("disallowed function") } else { Ok(()) }
            }

            fn validate_type(&mut self) -> Result<(), Self::Error> {
                self.checked.push("type");
                Ok(())
            }
        }

        let mut binder = Binder::default();
        let mut facts = ResolvedExpressionFacts {
            references: 2,
            has_subquery: true,
            has_udf: true,
            has_in_list: true,
            has_fulltext: true,
        };
        assert_eq!(bind_scalar_expression(&mut binder, &facts), Err(Subquery));
        assert!(binder.replaced.is_empty());
        facts.has_subquery = false;
        assert_eq!(
            bind_scalar_expression(&mut binder, &facts),
            Err(Reference(1, UnknownTable)),
        );
        assert_eq!(binder.replaced, [0]);
        facts.references = 0;
        assert_eq!(bind_scalar_expression(&mut binder, &facts), Err(Udf));
        assert!(binder.checked.is_empty());
        facts.has_udf = false;
        facts.has_in_list = false;
        facts.has_fulltext = false;
        binder.reject_functions = true;
        assert_eq!(bind_scalar_expression(&mut binder, &facts), Err(Engine("disallowed function")));
        assert_eq!(binder.checked, ["formalize", "functions"]);
    }
}
