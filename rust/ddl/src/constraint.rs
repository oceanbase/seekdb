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

use super::Ddl;
use catalog::{Check, Relation};

pub struct GeneratedColumn<'a> {
    pub name: &'a [u8],
    pub bind: Box<dyn FnOnce(&catalog::Relation, usize) -> error::Result<query::Expr> + 'a>,
}

/// Bound once the relation has its final column identities. Both creation
/// and alteration install generated columns before compiling CHECKs.
#[derive(Default)]
pub struct TableExpressions<'a> {
    pub generated: Vec<GeneratedColumn<'a>>,
    pub checks: Vec<CheckChange<'a>>,
}

impl TableExpressions<'_> {
    pub(super) fn is_empty(&self) -> bool {
        self.generated.is_empty() && self.checks.is_empty()
    }
}

/// Bind new checks to the final column layout, including columns added
/// in the same statement. The expression binder belongs to SQL.
pub enum CheckChange<'a> {
    Add {
        name: Option<&'a str>,
        state: catalog::CheckState,
        no_inherit: bool,
        bind: Box<dyn FnOnce(&Relation) -> error::Result<query::Expr> + 'a>,
    },
    Validate(&'a [u8]),
    Enforcement { name: &'a [u8], enabled: bool, inherited: bool },
    Inherit(std::sync::Arc<catalog::InheritedCheck>),
}

impl CheckChange<'_> {
    pub(super) fn explicit_name(&self) -> Option<&str> {
        match self {
            Self::Add { name, .. } => *name,
            _ => None,
        }
    }
}

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(super) fn add_unique_indexes(
        &self,
        catalog: &catalog::CatalogEdit<'_>,
        edit: &mut catalog::TableEdit,
        constraints: Vec<catalog::InlineIndex>,
    ) -> error::Result<()> {
        let roots = catalog.new_relations(constraints.len())?;
        let mut tablets = Vec::with_capacity(roots.len());
        for (request, root) in constraints.into_iter().zip(roots) {
            catalog.add_constraint_index(edit, &request, root)?;
            tablets.push(root.tablet());
        }
        self.storage.stage_roots(&tablets)?;
        Ok(())
    }

    pub(super) fn publish_revision(
        &self,
        catalog: &catalog::CatalogEdit<'_>,
        mut edit: catalog::TableEdit,
    ) -> error::Result<()> {
        edit.advance_revision()?;
        self.storage.stage_revision(edit.table().tablet,
            edit.table().revision,
        )?;
        Ok(catalog.stage_table(edit, catalog::TableChange::Storage)?)
    }

    /// Bind the parent's definition once. Leaves only translate column IDs.
    pub(super) fn stage_parent_checks<'a>(
        &self,
        table: &Relation,
        changes: Vec<CheckChange<'a>>,
        children: &mut [Option<super::Alteration<'a>>],
    ) -> error::Result<()> {
        for change in changes {
            match change {
                CheckChange::Add {
                    name,
                    state,
                    no_inherit,
                    bind,
                } => {
                    let expression = bind(table)?;
                    let check = self.with_catalog(|catalog| {
                        Ok(std::sync::Arc::new(
                            catalog.stage_parent_check(table, name, expression, state, no_inherit)?,
                        ))
                    })?;
                    for child in children.iter_mut().flatten() {
                        child.expressions.checks.push(CheckChange::Inherit(check.clone()));
                    }
                }
                CheckChange::Validate(name) => {
                    self.with_catalog(|catalog| Ok(catalog.stage_validation(table, name)?))?;
                    for child in children.iter_mut().flatten() {
                        child.expressions.checks.push(CheckChange::Validate(name));
                    }
                }
                CheckChange::Enforcement { name, enabled, inherited } => {
                    self.with_catalog(|catalog| Ok(catalog.stage_check_enforcement(table, name, enabled, inherited)?))?;
                    for child in children.iter_mut().flatten() {
                        child.expressions.checks.push(CheckChange::Enforcement { name, enabled, inherited: true });
                    }
                }
                CheckChange::Inherit(_) => return Err(catalog::Error::InvalidCatalog.into()),
            }
        }
        Ok(())
    }

    pub(super) fn prepare_virtuals(
        &self,
        table: &mut Relation,
    ) -> error::Result<Vec<(usize, row_store::RowExpression)>> {
        if !table.codec().has_virtual_columns() {
            return Ok(Vec::new());
        }
        self.with_catalog(|catalog| Ok(catalog.resolve_virtuals(table)?))
    }

    pub(super) fn stage_generated(
        &self,
        target: &Relation,
        declarations: Vec<GeneratedColumn<'_>>,
    ) -> error::Result<Vec<(usize, row_store::RowExpression)>> {
        if declarations.is_empty() {
            return Ok(Vec::new());
        }
        let mut expressions = Vec::with_capacity(declarations.len());
        for declaration in declarations {
            let slot = target
                .codec()
                .columns()
                .iter()
                .position(|c| c.name == declaration.name)
                .ok_or(catalog::Error::MissingColumn)?;
            let value = (declaration.bind)(target, slot)?;
            // Compare after the inherited expressions have been remapped
            // to the same child attributes, regardless of parent order.
            if let Some((_, existing)) = expressions.iter().find(|(index, _)| *index == slot) {
                if existing != &value {
                    return Err(catalog::Error::GenerationConflict(
                        std::str::from_utf8(declaration.name)?.into()).into());
                }
            } else {
                expressions.push((slot, value));
            }
        }
        self.with_catalog(|catalog| Ok(catalog.stage_generated(target, expressions)?))
    }

    pub(super) fn stage_checks(
        &self,
        table: &Relation,
        changes: Vec<CheckChange<'_>>,
        ordinary_child: bool,
        check_names: &mut Vec<String>,
        merged: &mut Vec<String>,
    ) -> error::Result<Vec<Check>> {
        let mut checks = Vec::new();
        let mut unnamed = 0;
        for change in changes {
            // Each name allocation and validation sees preceding changes.
            let check = self.with_catalog(|catalog| {
                Ok(match change {
                    CheckChange::Add {
                        name,
                        state,
                        no_inherit,
                        bind,
                    } => {
                        let expression = bind(table)?;
                        // Allocate anonymous names on the root only. A child may
                        // have its own similarly named CHECK or a different layout.
                        let generated = name.is_none() && !no_inherit;
                        let name = if generated && ordinary_child {
                            let inherited = check_names.get(unnamed).ok_or(catalog::Error::InvalidCatalog)?;
                            unnamed += 1;
                            Some(inherited.as_str())
                        } else {
                            name
                        };
                        if let Some(name) = name.filter(|_| ordinary_child) {
                            if catalog.merge_ordinary_check(table, name, &expression, state)? {
                                merged.push(name.to_owned());
                                return Ok(None);
                            }
                        }
                        let check = catalog.stage_check(table, name, expression, state, no_inherit)?;
                        if generated && !ordinary_child {
                            check_names.push(check.name().into());
                        }
                        state.validated().then_some(check)
                    }
                    CheckChange::Validate(name) => catalog.stage_validation(table, name)?,
                    CheckChange::Enforcement { name, enabled, inherited } =>
                        catalog.stage_check_enforcement(table, name, enabled, inherited)?,
                    CheckChange::Inherit(check) => match catalog.inherit_check(table, &check)? {
                        catalog::CheckInheritance::Added(program) => program,
                        catalog::CheckInheritance::Merged(name) => {
                            merged.push(name);
                            None
                        }
                    },
                })
            })?;
            checks.extend(check);
        }
        Ok(checks)
    }
}
