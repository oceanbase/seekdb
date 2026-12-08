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

use sql_parser::{
    Node, RoutineCharacteristic, RoutineMutationAction, RoutineMutationSyntax,
    StandaloneRoutineKind,
};

pub struct RoutineName {
    pub database: Box<[u8]>,
    pub name: Box<[u8]>,
}

pub struct RoutineTarget {
    pub name: RoutineName,
    pub needs_database: bool,
    pub found: bool,
}

pub trait RoutineCatalog {
    type Error;

    fn target(&mut self, syntax: &RoutineMutationSyntax<'_>) -> Result<RoutineTarget, Self::Error>;
    fn prepare_alter(
        &mut self,
        characteristics: &[RoutineCharacteristic<'_>],
    ) -> Result<(), Self::Error>;
}

pub enum BindError<E> {
    Catalog(E),
    NoDatabase,
    Missing(StandaloneRoutineKind, RoutineName),
}

enum Mutation {
    Drop { if_exists: bool },
    Alter,
}

pub struct RoutineMutation {
    pub name: RoutineName,
    pub kind: StandaloneRoutineKind,
    action: Mutation,
}

pub trait RoutineMutationService {
    type Error;

    fn drop_routine(
        &mut self,
        name: &RoutineName,
        kind: StandaloneRoutineKind,
        if_exists: bool,
    ) -> Result<(), Self::Error>;

    fn alter_routine(&mut self) -> Result<(), Self::Error>;
}

impl RoutineMutation {
    pub fn bind<C: RoutineCatalog>(
        statement: &Node,
        catalog: &mut C,
    ) -> Result<Option<Self>, BindError<C::Error>> {
        let Some(syntax) = statement.routine_mutation() else {
            return Ok(None);
        };
        let target = catalog.target(&syntax).map_err(BindError::Catalog)?;
        let drop_function = syntax.kind == StandaloneRoutineKind::Function
            && matches!(&syntax.action, RoutineMutationAction::Drop { .. });
        if target.needs_database && !drop_function {
            return Err(BindError::NoDatabase);
        }
        let action = match &syntax.action {
            RoutineMutationAction::Drop { if_exists } => Mutation::Drop {
                if_exists: *if_exists,
            },
            RoutineMutationAction::Alter { .. } => {
                if !target.found {
                    return Err(BindError::Missing(syntax.kind, target.name));
                }
                let changes: Vec<_> = syntax.action.characteristics().collect();
                catalog
                    .prepare_alter(&changes)
                    .map_err(BindError::Catalog)?;
                Mutation::Alter
            }
        };
        Ok(Some(Self {
            name: target.name,
            kind: syntax.kind,
            action,
        }))
    }

    pub fn execute<S: RoutineMutationService>(&self, service: &mut S) -> Result<(), S::Error> {
        match self.action {
            Mutation::Drop { if_exists } => service.drop_routine(&self.name, self.kind, if_exists),
            Mutation::Alter => service.alter_routine(),
        }
    }
}
