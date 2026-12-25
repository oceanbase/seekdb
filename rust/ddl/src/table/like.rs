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

use crate::{CheckChange, Ddl, GeneratedColumn, TableExpressions};
use catalog::{LikeOptions, TableCopy, TableName};

impl<S: catalog_storage::SchemaChange> Ddl<'_, S> {
    pub(crate) fn inheritance_source(&self, name: TableName<'_>) -> error::Result<TableCopy> {
        self.with_catalog(|edit| Ok(edit.ordinary_parent(name)?))
    }

    pub(crate) fn link_parents(
        &self,
        name: TableName<'_>,
        parents: &catalog::Parents,
    ) -> error::Result<()> {
        self.with_catalog(|edit| Ok(edit.link_parents(name, parents)?))
    }

    pub(crate) fn copy_definition(
        &self,
        name: TableName<'_>,
        options: LikeOptions,
    ) -> error::Result<TableCopy> {
        self.with_catalog(|catalog| Ok(catalog.copy_definition(name, options)?))
    }

    pub(crate) fn copy_expressions<'a>(
        &'a self,
        source: &'a TableCopy,
        expressions: &mut TableExpressions<'a>,
    ) {
        for (name, value) in &source.generated {
            expressions.generated.push(GeneratedColumn {
                name,
                bind: Box::new(move |target, _| {
                    self.with_catalog(|edit| Ok(edit.project_copy(source, target, value)?))
                }),
            });
        }
        for check in &source.checks {
            expressions.checks.push(CheckChange::Add {
                name: Some(&check.name),
                state: if check.enforced { catalog::CheckState::Validated } else { catalog::CheckState::NotEnforced },
                no_inherit: check.no_inherit,
                bind: Box::new(move |target| {
                    self.with_catalog(|edit| Ok(edit.project_copy(source, target, &check.expression)?))
                }),
            });
        }
    }

    pub(crate) fn finish_copy(&self, name: TableName<'_>, copy: &TableCopy) -> error::Result<()> {
        for (column, comment) in &copy.comments {
            self.comment(name, catalog::CommentTarget::Column(column), Some(comment))?;
        }
        for (constraint, comment) in &copy.constraint_comments {
            self.comment(name, catalog::CommentTarget::Constraint(constraint), Some(comment))?;
        }
        for (index, comment) in &copy.indexes {
            self.with_catalog(|edit| self.populate_indexes(edit.copy_index(name, *index, comment.as_deref())?))?;
        }
        self.with_catalog(|edit| Ok(edit.install_copied_statistics(name, copy)?))
    }
}
