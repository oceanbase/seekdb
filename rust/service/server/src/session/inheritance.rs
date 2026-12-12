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

use super::{table_name, QueryError, Session, TableReference};
use parser::{Node, Span, TableNameSyntax};

impl Session {
    pub(super) fn inherit_definition(
        &self,
        source: &[u8],
        elements: Span,
        parents: &[Node],
    ) -> Result<Vec<u8>, QueryError> {
        let snapshot = self
            .instance
            .engine()
            .snapshot(self.active.as_ref())
            .map_err(QueryError::Transaction)?;
        let mut inherited = Vec::new();
        let mut names = std::collections::HashMap::new();
        for relation in parents {
            let parent = TableNameSyntax::from_relation(relation);
            let target = TableReference {
                database: parent.database.map(Node::as_text),
                name: parent.table.as_text(),
            };
            let name = table_name(self.database.as_bytes(), target)?;
            let table = self
                .instance
                .find_table(&snapshot, name)
                .map_err(QueryError::storage)?
                .ok_or_else(|| {
                    QueryError::semantic("42P01", format!("relation {:?} does not exist", name.table))
                })?;
            let parsed = parser::parse(
                &table.definition,
                parser::SqlMode::postgres(),
                parser::ParseMode::Sql,
                parser::StackBounds {
                    low: 0,
                    high: usize::MAX,
                },
            )
            .map_err(|_| QueryError::InvalidRow)?;
            let create = parsed.root().create_table().ok_or(QueryError::InvalidRow)?;
            if create.partition.is_some() {
                return Err(QueryError::semantic(
                    "0A000",
                    format!("cannot inherit from partitioned table {:?}", name.table),
                ));
            }
            for element in create.elements {
                if let Some(check) = element.check_constraint() {
                    if !check.no_inherit {
                        let span = element.span();
                        inherited.push(table.definition[span.start..span.end].to_vec());
                    }
                    continue;
                }
                let Some(field) = element.as_column_definition() else {
                    continue;
                };
                let [name] = parser::name_parts(field.name) else {
                    return Err(QueryError::InvalidRow);
                };
                let span = element.span();
                let mut declaration = table.definition[span.start..span.end].to_vec();
                for attr in field.attributes.iter().rev() {
                    if attr.check_constraint().is_some_and(|check| check.no_inherit) {
                        let range = attr.span();
                        declaration.drain(range.start - span.start..range.end - span.start);
                    }
                }
                if let Some(existing) = names.get(name.as_text()) {
                    if existing != &declaration {
                        return Err(QueryError::Unsupported);
                    }
                    continue;
                }
                names.insert(name.as_text().to_vec(), declaration.clone());
                inherited.push(declaration);
            }
        }
        if elements.end > elements.start {
            let parsed = parser::parse(
                source,
                parser::SqlMode::postgres(),
                parser::ParseMode::Sql,
                parser::StackBounds {
                    low: 0,
                    high: usize::MAX,
                },
            )
            .map_err(|_| QueryError::Syntax)?;
            let create = parsed.root().create_table().ok_or(QueryError::InvalidRow)?;
            for element in create.elements {
                let span = element.span();
                let declaration = &source[span.start..span.end];
                if let Some(field) = element.as_column_definition() {
                    let [name] = parser::name_parts(field.name) else {
                        return Err(QueryError::InvalidRow);
                    };
                    if let Some(existing) = names.get(name.as_text()) {
                        if existing.trim_ascii() != declaration.trim_ascii() {
                            return Err(QueryError::Unsupported);
                        }
                        continue;
                    }
                }
                inherited.push(declaration.to_vec());
            }
        }
        let mut definition = source.to_vec();
        definition.splice(elements.start..elements.end, inherited.join(&b','));
        Ok(definition)
    }
}
