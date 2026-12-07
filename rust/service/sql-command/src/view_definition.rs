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

use sql_parser::{ViewCheck, ViewDefinition};
use std::collections::HashSet;

#[derive(Clone, Copy)]
pub enum ViewChange {
    Create,
    Replace,
    Alter,
}

impl ViewChange {
    pub fn requires_drop_privilege(self) -> bool {
        !matches!(self, Self::Create)
    }
}

pub struct ViewColumnFacts {
    pub projected: usize,
    pub normalized_aliases: Vec<Box<[u8]>>,
}

pub enum ViewBindError<E> {
    Semantic(E),
    WrongColumnCount,
    DuplicateAlias(Box<[u8]>),
}

pub struct ViewCommand {
    pub change: ViewChange,
}

pub trait ViewDefinitionService {
    type Error;

    fn bind_target(&mut self, change: ViewChange) -> Result<(), Self::Error>;
    fn bind_query(&mut self) -> Result<ViewColumnFacts, Self::Error>;
    fn assemble_schema(
        &mut self,
        generate_aliases: bool,
        check: ViewCheck,
        needs_drop_privilege: bool,
    ) -> Result<(), Self::Error>;
}

pub trait ViewService {
    type Error;
    fn create_view(&mut self, change: ViewChange) -> Result<(), Self::Error>;
}

impl ViewCommand {
    pub fn bind<S: ViewDefinitionService>(
        syntax: &ViewDefinition<'_>,
        service: &mut S,
    ) -> Result<Self, ViewBindError<S::Error>> {
        let change = if syntax.alter {
            ViewChange::Alter
        } else if syntax.replace {
            ViewChange::Replace
        } else {
            ViewChange::Create
        };
        service
            .bind_target(change)
            .map_err(ViewBindError::Semantic)?;
        let columns = service.bind_query().map_err(ViewBindError::Semantic)?;
        let generate_aliases = columns.normalized_aliases.is_empty();
        if !generate_aliases {
            let mut names = HashSet::with_capacity(columns.normalized_aliases.len());
            for (index, name) in columns.normalized_aliases.iter().enumerate() {
                if !names.insert(name.as_ref()) {
                    return if index + 1 == columns.projected {
                        Err(ViewBindError::DuplicateAlias(name.clone()))
                    } else {
                        Err(ViewBindError::WrongColumnCount)
                    };
                }
            }
            if names.len() != columns.projected {
                return Err(ViewBindError::WrongColumnCount);
            }
        }

        service
            .assemble_schema(
                generate_aliases,
                syntax.check,
                change.requires_drop_privilege(),
            )
            .map_err(ViewBindError::Semantic)?;
        Ok(Self { change })
    }

    pub fn execute<S: ViewService>(&self, service: &mut S) -> Result<(), S::Error> {
        service.create_view(self.change)
    }
}
