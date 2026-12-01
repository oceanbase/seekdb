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

pub struct TableAlteration {
    exchange_partition: bool,
}

#[derive(Clone, Copy)]
pub enum IndexAction {
    Add(AddedIndex),
    Drop,
    Other,
}

#[derive(Clone, Copy)]
pub enum AddedIndex {
    Observed,
    InternalBuild,
}

#[derive(Clone, Copy)]
pub enum ConstraintValidation {
    None,
    Add,
    ChangeState,
}

#[derive(Clone, Copy)]
pub enum ConstraintKind {
    Check,
    NotNull,
    Unknown,
}

pub struct ConstraintFact {
    pub kind: ConstraintKind,
    pub validated: bool,
    pub modify_validation: bool,
    pub column_count: usize,
    pub valid_column: bool,
}

pub struct ForeignKeyFact {
    pub modify_state: bool,
    pub modify_validation: bool,
    pub validated: bool,
}

pub struct PreparedAlteration {
    pub update_global_indexes: bool,
    pub drop_or_truncate_partition: bool,
    pub constraints: ConstraintValidation,
    pub foreign_key: Option<ForeignKeyFact>,
}

pub struct SubmittedAlteration {
    pub tasks: Vec<i64>,
    pub primary_task: i64,
    pub retry: bool,
    pub verify_indexes: bool,
    pub rebuild: bool,
    pub instant_drop_with_lob: bool,
    pub index_results: usize,
}

pub enum AlterationError<E> {
    Service(E),
    InvalidConstraint,
    MissingIndexResult,
}

pub trait AlterTableService {
    type Error;

    fn prepare(&mut self) -> Result<PreparedAlteration, Self::Error>;
    fn constraints(&mut self) -> Vec<ConstraintFact>;
    fn mark_validation_unneeded(&mut self, constraint: usize);
    fn index_actions(&mut self) -> Result<Vec<IndexAction>, Self::Error>;
    fn submit_alteration(&mut self, order: &[usize]) -> Result<SubmittedAlteration, Self::Error>;
    fn exchange_partition(&mut self) -> Result<SubmittedAlteration, Self::Error>;
    fn wait(&mut self, task: i64, retry: bool, cancellable: bool) -> Result<(), Self::Error>;
    fn refresh_schema(&mut self) -> Result<(), Self::Error>;
    fn check_own_index(&mut self, action: usize, result: usize) -> Result<(), Self::Error>;
    fn check_partition_index(&mut self, result: usize) -> Result<(), Self::Error>;
    fn drop_added_index(&mut self, action: usize, result: usize) -> Result<(), Self::Error>;
    fn observe_failed_index(&mut self);
}

impl TableAlteration {
    pub fn bind(statement: &Node) -> Option<Self> {
        let syntax = statement.alter_table()?;
        Some(Self {
            exchange_partition: syntax
                .actions
                .iter()
                .any(|action| action.kind() == NodeKind::PartitionExchange),
        })
    }

    pub fn execute<S: AlterTableService>(
        &self,
        service: &mut S,
    ) -> Result<(), AlterationError<S::Error>> {
        use AlterationError::Service;

        let request = service.prepare().map_err(Service)?;
        let check = self.prepare_constraints(service, request.constraints)?;
        let foreign_key = request
            .foreign_key
            .as_ref()
            .is_some_and(|key| key.validated && (!key.modify_state || key.modify_validation));
        let response = if self.exchange_partition {
            service.exchange_partition().map_err(Service)?
        } else {
            self.apply_alteration(&request, service)?
        };
        for validate in [
            check,
            foreign_key,
            response.rebuild || response.instant_drop_with_lob,
        ] {
            if validate {
                service.refresh_schema().map_err(Service)?;
                service
                    .wait(response.primary_task, response.retry, true)
                    .map_err(Service)?;
            }
        }
        Ok(())
    }

    fn prepare_constraints<S: AlterTableService>(
        &self,
        service: &mut S,
        validation: ConstraintValidation,
    ) -> Result<bool, AlterationError<S::Error>> {
        if matches!(validation, ConstraintValidation::None) {
            return Ok(false);
        }
        for (index, fact) in service.constraints().into_iter().enumerate() {
            let need_check = if matches!(validation, ConstraintValidation::ChangeState) {
                fact.modify_validation && fact.validated
            } else {
                match fact.kind {
                    ConstraintKind::Check => fact.validated,
                    ConstraintKind::NotNull if fact.column_count == 1 => {
                        fact.valid_column && fact.validated
                    }
                    _ => return Err(AlterationError::InvalidConstraint),
                }
            };
            if need_check {
                return Ok(true);
            }
            service.mark_validation_unneeded(index);
        }
        Ok(false)
    }

    fn apply_alteration<S: AlterTableService>(
        &self,
        request: &PreparedAlteration,
        service: &mut S,
    ) -> Result<SubmittedAlteration, AlterationError<S::Error>> {
        use AlterationError::Service;

        let mut cancellable = true;
        let mut order = Vec::new();
        let mut added = Vec::new();
        for (action, index) in service
            .index_actions()
            .map_err(Service)?
            .into_iter()
            .enumerate()
        {
            match index {
                IndexAction::Add(kind) => added.push((action, kind)),
                IndexAction::Drop => {
                    cancellable = false;
                    order.push(action);
                }
                IndexAction::Other => order.push(action),
            }
        }
        order.extend(added.iter().map(|(action, _)| *action));
        let response = service.submit_alteration(&order).map_err(Service)?;
        if !request.update_global_indexes {
            for task in &response.tasks {
                service
                    .wait(*task, response.retry, cancellable)
                    .map_err(Service)?;
            }
        }
        if request.update_global_indexes && request.drop_or_truncate_partition {
            for result in 0..response.index_results {
                service.check_partition_index(result).map_err(Service)?;
            }
        } else if response.verify_indexes && !response.tasks.is_empty() {
            self.verify_added_indexes(service, &added, response.index_results)?;
        }
        Ok(response)
    }

    fn verify_added_indexes<S: AlterTableService>(
        &self,
        service: &mut S,
        added: &[(usize, AddedIndex)],
        count: usize,
    ) -> Result<(), AlterationError<S::Error>> {
        use AlterationError::{MissingIndexResult, Service};

        for (result, (action, kind)) in added.iter().enumerate() {
            if matches!(kind, AddedIndex::InternalBuild) {
                continue;
            }
            if result >= count {
                return Err(MissingIndexResult);
            }
            if let Err(error) = service.check_own_index(*action, result) {
                for (index, (action, _)) in added.iter().enumerate().take(count) {
                    if index != result && service.drop_added_index(*action, index).is_err() {
                        service.observe_failed_index();
                        break;
                    }
                }
                return Err(Service(error));
            }
        }
        Ok(())
    }
}
