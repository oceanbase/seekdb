// Copyright (c) 2025 OceanBase.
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

//! A catalog snapshot and the SQL services that must use that same snapshot.
use super::{Ddl, Session};
use crate::session::environment::Environment;
use catalog::partition::{Datum, PartitionMap};
use ddl::command::{batch, execute::StatementAccess};

pub(super) struct Binding<'a> {
    pub env: &'a Environment<'a>,
    pub ddl: &'a Ddl<'a>,
    pub access: crate::rows::Access<'a>,
}

impl StatementAccess for Binding<'_> {
    fn resolver(&self) -> error::Result<catalog::Resolver<'_, '_>> {
        self.access.resolver()
    }

    fn table(&self, target: parser::TableReference<'_>) -> error::Result<catalog::Relation> {
        self.access.table(target)
    }

    fn with_columns<T>(
        &self,
        owner: catalog::TableName<'_>,
        bind: impl FnOnce(&dyn batch::Binding) -> error::Result<T>,
    ) -> error::Result<T> {
        let resolver = self.resolver()?;
        let functions = crate::session::functions::Calls::new(self.env.session, &self.access);
        functions.evaluate(|eval| {
            bind(&super::column_changes::Binding {
                env: self.env, ddl: self.ddl, resolver, owner, eval,
            })
        })
    }

    fn partition_bound(
        &self,
        schema: &str,
        map: &PartitionMap,
        node: &parser::Node,
        slot: usize,
    ) -> error::Result<Datum> {
        let lookup = binding::state::Binder::simple(self.resolver()?);
        let context = Session::compile_settings_for(self.env.settings()).binding(schema.as_bytes(), false);
        let value = binding::bind_scalar_expression(node, context, &lookup, binding::ScalarUse::PartitionBound)?;
        if matches!(value, query::Expr::Null) {
            return Ok(Datum::Null);
        }
        let assigned = binding::assignment_expression(&lookup, value, map.key_type(slot))
            .map_err(|err| ddl::command::partition::cast(err, map, slot, node))?;
        let program = codegen::row_expression(&assigned, &[]).map_err(|_| sql_error::unsupported())?;
        let functions = crate::session::functions::Calls::new(self.env.session, &self.access);
        functions.evaluate(|eval| Ok(Datum::from_value(&program.evaluate_with_context(&[], eval)?)?))
    }
}
