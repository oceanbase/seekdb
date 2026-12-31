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

use super::{CompiledWrite, ModifyTarget, PrimaryKeyLookup, SqlType, WriteKind, WriteOperation};
use crate::rows::BindingId;

/// No target handle, trigger state, EXPLAIN counters or RETURNING buffers
/// survive execution. Physical expressions share their immutable programs.
pub(crate) struct WriteTemplate {
    version: catalog::RelationVersion,
    operation: WriteOperation,
    delete_key: Option<PrimaryKeyLookup>,
    details: crate::diagnostic::RowDetails,
    parameters: Vec<Option<SqlType>>,
    parameter_types: std::collections::BTreeMap<usize, SqlType>,
}

impl WriteTemplate {
    pub(crate) fn capture(
        plan: &CompiledWrite<BindingId>, parameters: &[Option<SqlType>],
    ) -> Option<Self> {
        let ModifyTarget::Table(id) = &plan.table else { return None };
        if plan.terms.is_some() || plan.scan_slots.is_some() || plan.access.is_some()
            || !plan.checks.is_empty() || !plan.visibility.is_empty() || !plan.views.is_empty()
        {
            return None;
        }
        Some(Self {
            version: id.version, operation: plan.operation.clone(), delete_key: plan.delete_key,
            details: plan.details.clone(), parameters: parameters.to_vec(), parameter_types: plan.parameter_types.clone(),
        })
    }

    pub(crate) fn instantiate(
        &self, id: BindingId, kind: WriteKind, parameters: &[Option<SqlType>],
    ) -> Option<CompiledWrite<BindingId>> {
        if id.version != self.version || parameters != self.parameters { return None; }
        Some(CompiledWrite {
            terms: None, details: self.details.clone(), table: ModifyTarget::Table(id), kind,
            operation: self.operation.clone(), scan_slots: None, delete_key: self.delete_key,
            checks: Vec::new(), visibility: Vec::new(), views: Vec::new(), access: None,
            parameter_types: self.parameter_types.clone(),
        })
    }
}
