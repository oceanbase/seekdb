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

//! Shell declarations and base types using built-in input/output routines.
use crate::Ddl;
use catalog::{Oid, Resolver, TableName};
use catalog_storage::SchemaChange;
use parser::Node;

pub(super) fn create(
    ddl: &Ddl<'_, impl SchemaChange>,
    resolver: Resolver<'_, '_>,
    name: TableName<'_>,
    options: &[Node],
) -> error::Result<()> {
    match options {
        [] => ddl.execute(|catalog| Ok(catalog.create_shell(name)?)),
        [first, ..] if first.storage_parameter().is_some() => Err(sql_error::unsupported()),
        [input, output, storage, attributes @ ..] => {
            let mut collatable = false;
            let mut category = b'U';
            for attribute in attributes {
                match attribute.storage_parameter() {
                    Some((b"collatable", Some(b"true"))) => collatable = true,
                    Some((b"collatable", Some(b"false"))) => collatable = false,
                    Some((b"category", Some(raw))) => {
                        // PostgreSQL stores only the first printable ASCII byte.
                        let Some(&first @ b' '..=b'~') = raw.first() else {
                            let value = std::str::from_utf8(raw)?;
                            return Err(sql_error::Diagnostic::error(
                                sql_error::SqlState::INVALID_PARAMETER_VALUE,
                                format!(r#"invalid type category "{value}": must be simple ASCII"#),
                            )
                            .into());
                        };
                        category = first;
                    }
                    _ => return Err(sql_error::unsupported()),
                }
            }
            let id = resolver
                .type_oid(Some(name.schema), name.table)?
                .ok_or_else(sql_error::unsupported)?;
            let function = |node: &Node, arg| -> error::Result<_> {
                let relation = parser::TableNameSyntax::from_relation(node);
                let function = binding::declaration::object_name(&relation)?;
                resolver
                    .function_oid(
                        (!function.schema.is_empty()).then_some(function.schema),
                        function.table,
                        &[arg],
                    )?
                    .ok_or_else(sql_error::unsupported)
            };
            let input = function(input, Oid::CSTRING)?;
            let output = function(output, id)?;
            let storage = binding::declaration::signature_type(resolver, storage)?.oid();
            ddl.execute(|catalog| {
                Ok(catalog.complete_base_type(id, input, output, storage, collatable, category)?)
            })
        }
        _ => Err(sql_error::syntax()),
    }
}

impl<S: SchemaChange> Ddl<'_, S> {
    pub(crate) fn create_io_function(
        &self,
        name: TableName<'_>,
        arg: Oid,
        result: Oid,
        symbol: &str,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.create_io_function(name, arg, result, symbol)?))
    }
}
