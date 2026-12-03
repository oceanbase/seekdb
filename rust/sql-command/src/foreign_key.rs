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

use sql_parser::{ForeignKeySyntax, ReferenceAction, ReferenceEvent, TableNameSyntax};

#[derive(Clone, Copy)]
pub enum Action {
    Restrict,
    Cascade,
    SetNull,
    NoAction,
}

pub struct Actions {
    pub update: Action,
    pub delete: Action,
}

pub enum ActionError {
    InvalidOptions,
    SetDefault,
}

pub struct ForeignKeyDeclaration<'a> {
    pub parent: TableNameSyntax<'a>,
    pub name: Option<&'a [u8]>,
    pub columns: Vec<&'a [u8]>,
    pub parent_columns: Vec<&'a [u8]>,
    // Parent name resolution reports errors before reference actions.
    pub actions: Result<Actions, ActionError>,
}

impl<'a> ForeignKeyDeclaration<'a> {
    pub fn bind(syntax: ForeignKeySyntax<'a>) -> Self {
        let actions = Actions::bind(syntax.actions());
        Self {
            columns: syntax.columns().collect(),
            parent_columns: syntax.parent_columns().collect(),
            parent: syntax.parent,
            name: syntax.name,
            actions,
        }
    }
}

impl Actions {
    fn bind(
        options: impl ExactSizeIterator<Item = (ReferenceEvent, ReferenceAction)>,
    ) -> Result<Self, ActionError> {
        if options.len() > 2 {
            return Err(ActionError::InvalidOptions);
        }
        let mut update = None;
        let mut delete = None;
        for (event, action) in options {
            let action = match action {
                ReferenceAction::Restrict => Action::Restrict,
                ReferenceAction::Cascade => Action::Cascade,
                ReferenceAction::SetNull => Action::SetNull,
                ReferenceAction::NoAction => Action::NoAction,
                ReferenceAction::SetDefault => return Err(ActionError::SetDefault),
            };
            let slot = match event {
                ReferenceEvent::Update => &mut update,
                ReferenceEvent::Delete => &mut delete,
            };
            if slot.replace(action).is_some() {
                return Err(ActionError::InvalidOptions);
            }
        }
        Ok(Self {
            update: update.unwrap_or(Action::Restrict),
            delete: delete.unwrap_or(Action::Restrict),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StorageClass {
    Float,
    Double,
    DecimalInteger,
    Number,
    String,
    Other,
}

pub(crate) struct StorageColumn {
    pub code: i32,
    pub class: StorageClass,
    pub collation: i32,
    pub length: i32,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ColumnError {
    Arity,
    TooManyColumns,
    MissingColumn,
    Incompatible,
    ShortChildColumn,
}

pub(crate) trait ColumnCatalog {
    fn same_name(&self, slot: usize) -> bool;
    fn column_pair(&mut self, slot: usize) -> Option<(StorageColumn, StorageColumn)>;
}

pub(crate) fn validate_columns(
    catalog: &mut impl ColumnCatalog,
    child_count: usize,
    parent_count: usize,
    max_columns: usize,
    same_table: bool,
) -> Result<(), ColumnError> {
    use ColumnError::*;
    use StorageClass::*;

    if child_count != parent_count {
        return Err(Arity);
    }
    if child_count > max_columns {
        return Err(TooManyColumns);
    }
    for slot in 0..child_count {
        if same_table && catalog.same_name(slot) {
            return Err(Incompatible);
        }
        let (child, parent) = catalog.column_pair(slot).ok_or(MissingColumn)?;
        if child.code != parent.code
            && !matches!(
                (child.class, parent.class),
                (Float, Float) | (Double, Double) | (DecimalInteger, Number) | (Number, DecimalInteger)
            )
        {
            return Err(Incompatible);
        }
        if child.class == String {
            if child.collation != parent.collation {
                return Err(Incompatible);
            }
            if child.length < parent.length {
                return Err(ShortChildColumn);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn column(code: i32, class: StorageClass, collation: i32, length: i32) -> StorageColumn {
        StorageColumn { code, class, collation, length }
    }

    struct Columns {
        same_name: bool,
        columns: Option<(StorageColumn, StorageColumn)>,
    }

    impl ColumnCatalog for Columns {
        fn same_name(&self, _: usize) -> bool {
            self.same_name
        }

        fn column_pair(&mut self, _: usize) -> Option<(StorageColumn, StorageColumn)> {
            self.columns.take()
        }
    }

    #[test]
    fn resolves_arity_and_self_reference_before_missing_columns() {
        let mut catalog = Columns { same_name: true, columns: None };
        assert_eq!(validate_columns(&mut catalog, 2, 1, 1, true), Err(ColumnError::Arity));
        assert_eq!(validate_columns(&mut catalog, 2, 2, 1, true), Err(ColumnError::TooManyColumns));
        assert_eq!(validate_columns(&mut catalog, 1, 1, 1, true), Err(ColumnError::Incompatible));
        assert_eq!(validate_columns(&mut catalog, 1, 1, 1, false), Err(ColumnError::MissingColumn));
    }

    #[test]
    fn checks_collation_before_character_width_and_keeps_storage_aliases() {
        use ColumnError::*;
        use StorageClass::*;
        for (child, parent, expected) in [
            (column(1, String, 2, 4), column(1, String, 1, 8), Err(Incompatible)),
            (column(1, String, 1, 4), column(1, String, 1, 8), Err(ShortChildColumn)),
            (column(1, String, 1, 8), column(1, String, 1, 4), Ok(())),
            (column(2, Float, 0, 0), column(3, Float, 0, 0), Ok(())),
            (column(2, Float, 0, 0), column(3, Double, 0, 0), Err(Incompatible)),
            (column(2, DecimalInteger, 0, 0), column(3, Number, 0, 0), Ok(())),
            (column(2, Other, 0, 0), column(3, Other, 0, 0), Err(Incompatible)),
        ] {
            let mut catalog = Columns { same_name: false, columns: Some((child, parent)) };
            assert_eq!(validate_columns(&mut catalog, 1, 1, 1, false), expected);
        }
    }
}
