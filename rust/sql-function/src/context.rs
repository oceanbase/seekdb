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

//! All services are borrowed for one execution attempt. A prepared call never
//! captures a session, catalog snapshot or cancellation token.

use crate::FunctionError;
use sql_types::Oid;
use std::borrow::Cow;

#[derive(Clone, Copy)]
pub struct FunctionContext<'execution> {
    pub session: &'execution sql_session::StatementSession<'execution>,
    pub services: &'execution dyn ExecutionServices,
    pub control: &'execution dyn ExecutionControl,
}

pub trait ExecutionServices {
    fn creation_namespace(&self) -> Result<Option<&str>, FunctionError>;
    fn client_is_blocked_by(&self, client_id: u32, owners: &[u32]) -> Result<bool, FunctionError>;
    fn procedure_label(&self, function_oid: Oid) -> Result<Cow<'_, str>, FunctionError>;
}

pub trait ExecutionControl {
    fn check(&self) -> Result<(), FunctionError>;
}
