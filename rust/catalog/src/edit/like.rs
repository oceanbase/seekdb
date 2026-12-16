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

//! LIKE copies independent definitions. Stored expressions are projected
//! onto new column identities, and only the new relation owns the copies.
use super::*;
use catalog_types::column_history::ColumnDefinition;
use query::Expr;
use std::collections::BTreeMap;

pub struct LikeOptions {
    pub defaults: bool,
    pub generated: bool,
    pub identity: bool,
    pub statistics: bool,
    pub indexes: bool,
    pub constraints: bool,
    pub comments: bool,
}

pub struct CopiedCheck {
    pub name: String,
    pub expression: Expr,
    pub no_inherit: bool,
    pub enforced: bool,
}

#[derive(Default)]
pub struct TableCopy {
    pub columns: Vec<ColumnDefinition>,
    pub not_null: Vec<NotNullName>,
    pub source: Option<Oid>,
    pub(super) statistics: Vec<super::statistics::CopiedStatistics>,
    pub indexes: Vec<Oid>,
    pub comments: Vec<(String, String)>,
    pub generated: Vec<(Vec<u8>, Expr)>,
    pub checks: Vec<CopiedCheck>,
    pub(super) source_ids: Vec<(Vec<u8>, u64)>,
}

impl CatalogEdit<'_> {
    pub fn copy_definition(
        &self,
        source: TableName<'_>,
        options: LikeOptions,
    ) -> Result<TableCopy, Error> {
        let class = self.lock_definition(
            source,
            &["r", "p", "c", "v"],
            catalog_storage::ObjectLockMode::AccessShare,
        )?;
        let read = self.writer().read;
        let mut result = TableCopy { source: Some(class.oid), ..TableCopy::default() };
        for attr in read.attributes(class.oid)? {
            if attr.attisdropped != 0 {
                continue;
            }
            let mut column = attr.definition_for_create(read, &class)?;
            result
                .source_ids
                .push((column.name.clone(), column.storage.id));
            column.key_position = 0;
            column.storage.autoincrement = false;
            column.storage.has_original_default = false;
            column.storage.original_default.clear();
            if let Some(identity) = &mut column.identity {
                if options.identity {
                    identity.sequence = Oid::INVALID;
                } else {
                    column.identity = None;
                }
            }
            if column.generated || !options.defaults {
                if column.generated && options.generated {
                    let value = read
                        .resolver()
                        .generation_expression(class.oid, &column.storage.current_default)?;
                    result.generated.push((column.name.clone(), value));
                } else {
                    column.storage.virtual_only = false;
                }
                column.generated = false;
                column.storage.has_current_default = false;
                column.storage.current_default_is_expression = false;
                column.storage.current_default.clear();
            }
            if options.comments {
                let address = ObjectAddress::column(class.oid, attr.attnum)?;
                if let Some(comment) = read.get::<Description>(address.description_key())? {
                    result.comments.push((attr.attname, comment.description));
                }
            }
            result.columns.push(column);
        }
        for c in read.children::<Constraint>(Oid(2665), class.oid)? {
            match c.contype.as_str() {
                "n" => result.not_null.push(NotNullName {
                    validated: c.convalidated != 0,
                    no_inherit: c.connoinherit != 0,
                    column: read.required_column(&c)?.attname.into_bytes(),
                    constraint: c.conname,
                }),
                "c" if options.constraints => {
                    let (expr, _) = read.check_expression(&c)?;
                    result.checks.push(CopiedCheck {
                        name: c.conname,
                        expression: expr,
                        no_inherit: c.connoinherit != 0,
                        enforced: c.conenforced != 0,
                    });
                }
                _ => {}
            }
        }
        if options.statistics {
            result.statistics = read.copy_statistics(class.oid, options.comments)?;
        }
        if options.indexes {
            result.indexes = read
                .children::<IndexEntry>(Oid(2678), class.oid)?
                .into_iter()
                .map(|idx| idx.indexrelid)
                .collect();
        }
        Ok(result)
    }

    pub fn project_copy(
        &self,
        copy: &TableCopy,
        owner: &crate::Relation,
        expr: &Expr,
    ) -> Result<Expr, Error> {
        let mut ids = BTreeMap::new();
        for (name, id) in &copy.source_ids {
            let column = owner
                .codec()
                .columns()
                .iter()
                .find(|c| c.name == *name)
                .ok_or(Error::InvalidCatalog)?;
            ids.insert(*id, column.id);
        }
        query::codec::project_expression(
            owner.oid(),
            expr.clone(),
            &ids,
            &self.writer().read.resolver(),
        )
        .map_err(|_| Error::InvalidCatalog)
    }
}
