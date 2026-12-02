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
