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

//! Bind USING against the original layout and preserve defaults in the new type.
use super::{changes::Conversion, Alteration};
use crate::host::{Evaluator, Expressions};
use catalog_types::column_history::ColumnDefinition;

impl<'a> Alteration<'a> {
    pub(in crate::table) fn bind_conversions(
        &mut self,
        runtime: &impl Expressions,
        evaluator: &'a dyn Evaluator,
        resolver: catalog::Resolver<'_, '_>,
        name: catalog::TableName<'_>,
        source: catalog::ColumnTarget<'_>,
        conversions: Vec<(u64, &parser::Node, bool)>,
    ) -> error::Result<()> {
        if conversions.is_empty() {
            return Ok(());
        }
        let metadata = source.binding_metadata(name.schema)?;
        let virtuals = source.virtual_columns(resolver)?;
        let original = source.schema();
        let ids: Vec<_> = original
            .columns
            .iter()
            .filter(|c| c.lifetime.contains(original.generation))
            .map(|c| c.definition.storage.id)
            .collect();
        for (id, node, explicit) in conversions {
            let state = self.type_changes.get_mut(&id).ok_or(catalog::Error::InvalidCatalog)?;
            match state {
                Conversion::Preserve => continue,
                Conversion::Bound => return Err(catalog::Error::InvalidCatalog.into()),
                Conversion::Pending => {}
            }
            let old = &original
                .columns
                .iter()
                .find(|c| c.definition.storage.id == id)
                .ok_or(catalog::Error::InvalidCatalog)?
                .definition;
            let new = &mut self
                .schema
                .columns
                .iter_mut()
                .find(|c| c.definition.storage.id == id && c.lifetime.contains(self.schema.generation))
                .ok_or(catalog::Error::InvalidCatalog)?
                .definition;
            let ty = new.sql_type.clone().ok_or(catalog::Error::InvalidCatalog)?;
            let changed = old.sql_type != new.sql_type;
            if new.generated && changed {
                new.storage.current_default = convert_generation(resolver, source.oid(), new, ty.clone())?;
                self.regenerated.insert(id);
            }
            if !new.generated || !new.storage.virtual_only {
                let mut expr = crate::expressions::bind_row(
                    runtime,
                    name,
                    resolver,
                    metadata.clone(),
                    node,
                    crate::ExpressionUse::Assignment(ty.clone()),
                )
                .map_err(|error| {
                    if error
                        .downcast_ref::<sql_error::Diagnostic>()
                        .is_some_and(|d| d.state == sql_error::SqlState::DATATYPE_MISMATCH)
                    {
                        cast_error(
                            &new.name,
                            ty.clone(),
                            if explicit { CastSource::Using } else { CastSource::Column },
                        )
                    } else {
                        error
                    }
                })?;
                // A default replaced by another subcommand is already in the target type.
                if !new.generated
                    && new.storage.has_current_default
                    && changed
                    && old.storage.current_default == new.storage.current_default
                {
                    new.storage.current_default = convert_default(resolver, old, ty.clone())?;
                }
                if !matches!(&expr, query::Expr::Column(query::ColumnRef::Column(v))
                    if v.identity == query::ColumnIdentity::Catalog(query::CatalogColumnId(id)) && v.column_type.sql_type == ty)
                {
                    virtuals.expand_row(&mut expr);
                    let target = row_store::RowCodec::column_type(new)?.sql_type;
                    self.transforms.insert(id, evaluator.row_assignment(&expr, &ids, target)?);
                }
            }
            *state = Conversion::Bound;
        }
        Ok(())
    }
}

fn convert_generation(
    resolver: catalog::Resolver<'_, '_>,
    owner: catalog::Oid,
    column: &ColumnDefinition,
    target: sql_types::SqlType,
) -> error::Result<Vec<u8>> {
    let lookup = binding::state::Binder::simple(resolver);
    let storage = &column.storage;
    let expression = resolver.generation_expression(owner, &storage.current_default)?;
    let assigned = binding::assignment_expression(&lookup, expression, target.clone()).map_err(|error| {
        if !error
            .downcast_ref::<sql_error::Diagnostic>()
            .is_some_and(|d| d.state == sql_error::SqlState::DATATYPE_MISMATCH)
        {
            return error;
        }
        let source = if storage.virtual_only { CastSource::Virtual } else { CastSource::Stored };
        cast_error(&column.name, target, source)
    })?;
    let (bytes, _) = query::codec::encode_expressions(owner, vec![assigned], &resolver)
        .map_err(|_| sql_error::unsupported())?;
    Ok(bytes)
}

fn convert_default(
    resolver: catalog::Resolver<'_, '_>,
    old: &ColumnDefinition,
    target: sql_types::SqlType,
) -> error::Result<Vec<u8>> {
    let source = old.sql_type.as_ref().and_then(|ty| ty.builtin()).ok_or_else(sql_error::unsupported)?;
    let dest = target.builtin().ok_or_else(sql_error::unsupported)?;
    let lookup = binding::state::Binder::simple(resolver);
    if !binding::can_assign(&lookup, source, dest)? {
        return Err(cast_error(&old.name, target, CastSource::Default));
    }
    let value = query::codec::decode_default(&old.storage.current_default, &resolver)
        .map_err(|_| catalog::Error::InvalidCatalog)?;
    let assigned = binding::assignment_expression(&lookup, value, target)?;
    query::codec::encode_default(assigned, &resolver).map_err(|_| sql_error::unsupported())
}

enum CastSource {
    Column,
    Using,
    Default,
    Stored,
    Virtual,
}

fn cast_error(name: &[u8], target: sql_types::SqlType, source: CastSource) -> error::Error {
    let name = String::from_utf8_lossy(name);
    let ty = target.builtin().map_or("unknown", |t| t.display_name());
    let prefix = match source {
        CastSource::Column | CastSource::Stored => "",
        CastSource::Using => "result of USING clause for ",
        CastSource::Default => "default for ",
        CastSource::Virtual => "generation expression for ",
    };
    let mut error = sql_error::Diagnostic::error(
        sql_error::SqlState::DATATYPE_MISMATCH,
        format!(r#"{prefix}column "{name}" cannot be cast automatically to type {ty}"#),
    );
    if matches!(source, CastSource::Using) {
        error.hint = Some("You might need to add an explicit cast.".into());
    } else if matches!(source, CastSource::Column) {
        error.hint = Some(format!(r#"You might need to specify "USING {name}::{ty}"."#));
    }
    error.into()
}
