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

//! Shell declarations and the two supported base type layouts.
use crate::Ddl;
use catalog::{Oid, Resolver, TableName};
use catalog_storage::SchemaChange;
use parser::Node;

pub(super) fn create(
    runtime: &impl crate::host::Routines,
    ddl: &Ddl<'_, impl SchemaChange>,
    resolver: Resolver<'_, '_>,
    name: TableName<'_>,
    options: &[Node],
) -> error::Result<()> {
    match options {
        [] => ddl.create_shell(name).map(|_| ()),
        [first, ..] if first.storage_parameter().is_some() => {
            complete_fixed_type(runtime, ddl, resolver, name, options)
        }
        [input, output, storage, modifiers @ ..] => {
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
            let mut category = None;
            let mut collatable = false;
            for option in modifiers {
                if option.kind() == parser::NodeKind::Missing && !collatable {
                    collatable = true;
                } else if let [value] = option.as_text() {
                    if category.replace(*value).is_some() {
                        return Err(sql_error::syntax());
                    }
                } else {
                    return Err(sql_error::syntax());
                }
            }
            ddl.complete_base_type(
                id,
                input,
                output,
                catalog::BaseLayout::Like {
                    storage,
                    collatable,
                    category: category.unwrap_or(b'U'),
                },
            )
        }
        _ => Err(sql_error::syntax()),
    }
}

fn complete_fixed_type(
    runtime: &impl crate::host::Routines,
    ddl: &Ddl<'_, impl SchemaChange>,
    resolver: Resolver<'_, '_>,
    name: TableName<'_>,
    options: &[Node],
) -> error::Result<()> {
    let mut args = std::collections::BTreeMap::new();
    for option in options {
        let (key, value) = option.storage_parameter().ok_or_else(sql_error::syntax)?;
        let key = std::str::from_utf8(key)?;
        if !matches!(
            key,
            "input" | "output" | "internallength" | "alignment" | "typmod_in" | "typmod_out"
        ) {
            return Err(sql_error::unsupported());
        }
        let value = std::str::from_utf8(value.ok_or_else(sql_error::syntax)?)?;
        if args.insert(key, value).is_some() {
            return Err(sql_error::syntax());
        }
    }
    let required = |key: &str| args.get(key).copied().ok_or_else(sql_error::unsupported);
    let size = required("internallength")?
        .parse::<i16>()
        .ok()
        .filter(|n| *n > 0)
        .ok_or_else(sql_error::unsupported)?;
    let alignment = match args.get("alignment").copied().unwrap_or("int4") {
        "char" => 'c',
        "int2" => 's',
        "int4" => 'i',
        "double" => 'd',
        _ => return Err(sql_error::unsupported()),
    };
    let modifiers = match (args.get("typmod_in"), args.get("typmod_out")) {
        (None, None) => None,
        (Some(&"numerictypmodin"), Some(&"numerictypmodout")) => Some((Oid(2917), Oid(2918))),
        _ => return Err(sql_error::unsupported()),
    };
    let id = resolver
        .type_oid(Some(name.schema), name.table)?
        .ok_or_else(sql_error::unsupported)?;
    let function = |key, arg| -> error::Result<Oid> {
        let proc = resolver
            .function_oid(None, required(key)?, &[arg])?
            .ok_or_else(sql_error::unsupported)?;
        let io = resolver.fixed_io(proc, size)?;
        if io.input != (key == "input") {
            return Err(sql_error::unsupported());
        }
        runtime.validate_io(&io)?;
        Ok(proc)
    };
    let input = function("input", Oid::CSTRING)?;
    let output = function("output", id)?;
    ddl.complete_base_type(
        id,
        input,
        output,
        catalog::BaseLayout::Fixed {
            size,
            alignment,
            modifiers,
        },
    )
}

impl<S: SchemaChange> Ddl<'_, S> {
    pub(crate) fn create_shell(&self, name: TableName<'_>) -> error::Result<Oid> {
        self.execute(|catalog| Ok(catalog.create_shell(name)?))
    }

    pub(crate) fn create_io_function(
        &self,
        name: TableName<'_>,
        arg: Oid,
        result: Oid,
        symbol: &str,
        library: Option<&str>,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.create_io_function(name, arg, result, symbol, library)?))
    }

    fn complete_base_type(
        &self,
        id: Oid,
        input: Oid,
        output: Oid,
        layout: catalog::BaseLayout,
    ) -> error::Result<()> {
        self.execute(|catalog| Ok(catalog.complete_base_type(id, input, output, layout)?))
    }
}
