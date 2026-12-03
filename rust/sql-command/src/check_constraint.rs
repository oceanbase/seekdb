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

use sql_parser::{CheckConstraintSyntax, Node};

pub struct CheckConstraint<'a> {
    pub name: Box<[u8]>,
    pub generated: bool,
    pub enforced: bool,
    pub expression: &'a Node,
}

pub enum CheckError<E> {
    NameService(E),
    EmptyName,
    LongName,
    DuplicateName(Box<[u8]>),
}

impl<'a> CheckConstraint<'a> {
    pub fn bind<'n, E>(
        syntax: CheckConstraintSyntax<'a>,
        names: impl Iterator<Item = &'n [u8]> + Clone,
        mut generate_name: impl FnMut() -> Result<Box<[u8]>, E>,
    ) -> Result<Self, CheckError<E>> {
        let generated = syntax.name.is_none();
        let name = loop {
            let candidate = match syntax.name {
                Some(b"") => return Err(CheckError::EmptyName),
                Some(name) => Box::from(name),
                None => generate_name().map_err(CheckError::NameService)?,
            };
            if candidate.len() > 64 {
                return Err(CheckError::LongName);
            }
            if !names
                .clone()
                .any(|name| name.eq_ignore_ascii_case(&candidate))
            {
                break candidate;
            }
            if !generated {
                return Err(CheckError::DuplicateName(candidate));
            }
        };
        Ok(Self {
            name,
            generated,
            enforced: syntax.enforced,
            expression: syntax.expression,
        })
    }
}

pub(crate) struct ExpressionShape {
    pub user_function: bool,
    pub subquery: bool,
    pub aggregate: bool,
    pub pseudo_column: bool,
    pub window_function: bool,
    pub variable: bool,
}

pub(crate) enum ShapeError {
    UserFunction,
    Subquery,
    Aggregate,
    PseudoColumn,
    WindowFunction,
    Variable,
}

impl ExpressionShape {
    pub(crate) fn validate(self) -> Result<(), ShapeError> {
        use ShapeError::*;
        [
            (self.user_function, UserFunction),
            (self.subquery, Subquery),
            (self.aggregate, Aggregate),
            (self.pseudo_column, PseudoColumn),
            (self.window_function, WindowFunction),
            (self.variable, Variable),
        ]
        .into_iter()
        .find_map(|(present, error)| present.then_some(error))
        .map_or(Ok(()), Err)
    }
}

pub(crate) struct Reference {
    pub system_function: bool,
    pub qualified: bool,
    pub matches_declared_column: bool,
}

pub(crate) struct Column {
    pub id: u64,
    pub hidden: bool,
    pub auto_increment: bool,
}

pub(crate) struct ExpressionType {
    pub integer_literal: bool,
    pub boolean_operator: bool,
    pub system_function: bool,
    pub tinyint_result: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ExpressionError<E> {
    Service(E),
    ImpureFunction,
    QualifiedColumn,
    MissingColumn,
    OtherColumn,
    AutoIncrement,
    NonBoolean,
}

pub(crate) trait ExpressionBinder {
    type Error;

    fn reference(&self, slot: usize) -> Reference;
    fn function_is_impure(&mut self, slot: usize) -> Result<bool, Self::Error>;
    fn link_function_argument(&mut self, previous: usize) -> Result<(), Self::Error>;
    fn bind_function(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn select_column(&mut self, slot: usize) -> Option<Column>;
    fn bind_selected_column(&mut self, slot: usize) -> Result<(), Self::Error>;
    fn publish_column_ids(&mut self, ids: &[u64]) -> Result<(), Self::Error>;
    fn formalize(&mut self) -> Result<ExpressionType, Self::Error>;
    fn store_expression(&mut self) -> Result<(), Self::Error>;
    fn publish_references(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn bind_expression<B: ExpressionBinder>(
    binder: &mut B,
    count: usize,
    column_level: bool,
) -> Result<(), (usize, ExpressionError<B::Error>)> {
    use ExpressionError::*;

    let mut functions = 0;
    let mut columns = Vec::new();
    for slot in 0..count {
        let service = |error| (slot, Service(error));
        let reference = binder.reference(slot);
        if reference.system_function {
            if binder.function_is_impure(slot).map_err(service)? {
                return Err((slot, ImpureFunction));
            }
            for previous in 0..functions {
                binder.link_function_argument(previous).map_err(service)?;
            }
            binder.bind_function(slot).map_err(service)?;
            functions += 1;
        } else {
            if reference.qualified {
                return Err((slot, QualifiedColumn));
            }
            if column_level && !reference.matches_declared_column {
                return Err((slot, OtherColumn));
            }
            let column = binder.select_column(slot)
                .filter(|column| column_level || !column.hidden)
                .ok_or((slot, MissingColumn))?;
            if column.auto_increment {
                return Err((slot, AutoIncrement));
            }
            if !columns.contains(&column.id) {
                columns.push(column.id);
            }
            binder.bind_selected_column(slot).map_err(service)?;
        }
    }

    let service = |error| (count, Service(error));
    binder.publish_column_ids(&columns).map_err(service)?;
    let result = binder.formalize().map_err(service)?;
    if !(result.integer_literal || result.boolean_operator
        || (result.system_function && result.tinyint_result))
    {
        return Err((count, NonBoolean));
    }
    binder.store_expression().map_err(service)?;
    binder.publish_references().map_err(service)
}

#[cfg(test)]
mod tests {
    use super::*;
    use sql_parser::{parse, ParseMode, SqlMode, StackBounds};

    #[test]
    fn check_shape_prefers_subquery_over_aggregate_and_variable() {
        let shape = ExpressionShape {
            user_function: false,
            subquery: true,
            aggregate: true,
            pseudo_column: false,
            window_function: false,
            variable: true,
        };
        assert!(matches!(shape.validate(), Err(ShapeError::Subquery)));
    }

    #[test]
    fn generated_check_names_retry_until_distinct() {
        let parsed = parse(
            b"CREATE TABLE t (v INT, CHECK (v > 0) NOT ENFORCED)",
            SqlMode::default(),
            ParseMode::Sql,
            StackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
        .unwrap_or_else(|_| panic!("invalid test SQL"));
        let table = parsed.root().create_table().unwrap();
        let syntax = table.elements[1].check_constraint().unwrap();
        let existing = [b"check_1".as_slice()];
        let mut candidates = [b"CHECK_1".as_slice(), b"check_2"].into_iter();
        let bound = CheckConstraint::bind(syntax, existing.into_iter(), || {
            candidates.next().map(Box::from).ok_or(())
        })
        .unwrap_or_else(|_| panic!("unused second name should bind"));
        assert_eq!(&*bound.name, b"check_2");
        assert!(bound.generated);
        assert!(!bound.enforced);
    }
}
