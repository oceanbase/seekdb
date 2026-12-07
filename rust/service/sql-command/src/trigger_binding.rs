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

use crate::routine_definition::{select_definer, RoutineActor, RoutineDefiner};
use crate::routine_mutation::RoutineName;
use crate::table_copy::TableName;
use sql_parser::{CreateTriggerSyntax, Node, TriggerOrderSyntax, TriggerSyntax};

pub struct TriggerOrdering {
    pub database_qualified: bool,
    pub reference_present: bool,
    pub same_table_and_event: bool,
    pub reference_name: Box<[u8]>,
}

pub struct DropTarget {
    pub name: RoutineName,
    pub base_table: Option<TableName>,
}

pub trait TriggerCatalog {
    type Error;

    fn begin_creation(&mut self) -> Result<RoutineActor, Self::Error>;
    fn prepare_definition(
        &mut self,
        syntax: &CreateTriggerSyntax<'_>,
        definer: RoutineDefiner<'_>,
    ) -> Result<TableName, Self::Error>;
    fn order(&mut self, order: TriggerOrderSyntax<'_>) -> Result<TriggerOrdering, Self::Error>;
    fn compile_body(&mut self, body: &Node) -> Result<(), Self::Error>;
    fn drop_target(&mut self, name: &Node) -> Result<DropTarget, Self::Error>;
}

pub enum TriggerBindError<E> {
    Catalog(E),
    DefinerDenied,
    OrderReference(Box<[u8]>),
    Missing,
}

pub struct CreateTrigger {
    pub base_table: TableName,
    pub if_not_exists: bool,
}

pub struct DropTrigger {
    pub target: DropTarget,
    pub if_exists: bool,
}

pub enum TriggerCommand {
    Create(CreateTrigger),
    Drop(DropTrigger),
}

impl TriggerCommand {
    pub fn bind<C: TriggerCatalog>(
        node: &Node,
        catalog: &mut C,
    ) -> Result<Option<Self>, TriggerBindError<C::Error>> {
        let Some(syntax) = node.trigger_command() else {
            return Ok(None);
        };
        let command = match syntax {
            TriggerSyntax::Create(mut syntax) => {
                let actor = catalog
                    .begin_creation()
                    .map_err(TriggerBindError::Catalog)?;
                if syntax.definer.is_some() && !actor.superuser {
                    return Err(TriggerBindError::DefinerDenied);
                }
                let definer = select_definer(syntax.definer.take(), &actor)
                    .ok_or(TriggerBindError::DefinerDenied)?;
                let base_table = catalog
                    .prepare_definition(&syntax, definer)
                    .map_err(TriggerBindError::Catalog)?;
                if let Some(order) = syntax.order.take() {
                    let ordering = catalog.order(order).map_err(TriggerBindError::Catalog)?;
                    if ordering.database_qualified
                        && (!ordering.reference_present || !ordering.same_table_and_event)
                    {
                        return Err(TriggerBindError::OrderReference(ordering.reference_name));
                    }
                }
                catalog
                    .compile_body(syntax.body)
                    .map_err(TriggerBindError::Catalog)?;
                Self::Create(CreateTrigger {
                    base_table,
                    if_not_exists: syntax.if_not_exists,
                })
            }
            TriggerSyntax::Drop { name, if_exists } => {
                let target = catalog
                    .drop_target(name)
                    .map_err(TriggerBindError::Catalog)?;
                if !if_exists && target.base_table.is_none() {
                    return Err(TriggerBindError::Missing);
                }
                Self::Drop(DropTrigger { target, if_exists })
            }
        };
        Ok(Some(command))
    }
}
