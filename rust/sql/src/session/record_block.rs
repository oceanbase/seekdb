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

use super::{
    compile_read, parse, table_name, DdlStatement, QueryError, Reply, Session, Statement, TransactionCommand,
    Value,
};
use sql_engine::{BlockStep, QuerySource, TableReference};
use std::collections::HashMap;

#[derive(Clone)]
enum Datum {
    Row {
        relation: Vec<u8>,
        fields: Vec<(Vec<u8>, Datum)>,
    },
    Field {
        relation: Option<Vec<u8>>,
        value: Value,
    },
}

impl Datum {
    fn relation(&self) -> Option<&[u8]> {
        match self {
            Self::Row { relation, .. } => Some(relation),
            Self::Field { relation, .. } => relation.as_deref(),
        }
    }

    fn get(&self, name: &[u8]) -> Result<Self, QueryError> {
        let Self::Row { fields, .. } = self else {
            return Err(QueryError::Unsupported);
        };
        fields
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .ok_or_else(|| {
                QueryError::semantic(
                    "42703",
                    format!("record has no field {:?}", String::from_utf8_lossy(name)),
                )
            })
    }

    fn drop_field(&mut self, relation: &[u8], arity: usize, slot: usize) -> Result<(), QueryError> {
        let affected = self.relation() == Some(relation);
        match self {
            Self::Row { fields, .. } => {
                if affected {
                    fields.remove(slot);
                }
                for (_, child) in fields {
                    child.drop_field(relation, arity, slot)?;
                }
            }
            Self::Field { value, .. } if affected => {
                crate::rows::record::change_field(value, arity, Some(slot))?
            }
            _ => {}
        }
        Ok(())
    }

    fn render(&self) -> Result<Option<String>, QueryError> {
        match self {
            Self::Row { fields, .. } => {
                let mut output = String::from("(");
                for (i, (_, child)) in fields.iter().enumerate() {
                    if i != 0 {
                        output.push(',');
                    }
                    if let Some(text) = child.render()? {
                        if text.is_empty()
                            || text.contains([',', '(', ')', '"', '\\'])
                            || text.contains(char::is_whitespace)
                        {
                            output.push('"');
                            for ch in text.chars() {
                                if matches!(ch, '"' | '\\') {
                                    output.push(ch)
                                }
                                output.push(ch);
                            }
                            output.push('"');
                        } else {
                            output.push_str(&text)
                        }
                    }
                }
                output.push(')');
                Ok(Some(output))
            }
            Self::Field { value, .. } => Ok(match value {
                Value::Null => None,
                Value::Text(bytes, _) => Some(String::from_utf8_lossy(bytes).into_owned()),
                Value::Signed(n) => Some(n.to_string()),
                Value::Float32(n) => Some(n.to_string()),
                Value::Float64(n) => Some(n.to_string()),
                _ => return Err(QueryError::Unsupported),
            }),
        }
    }
}

struct Variable<'a> {
    ty: &'a [u8],
    value: Option<Datum>,
}

fn assign(variable: &mut Variable<'_>, value: Option<Datum>) -> Result<(), QueryError> {
    if let Some(value) = &value {
        if variable.ty != b"record" && value.relation() != Some(variable.ty) {
            return Err(QueryError::semantic(
                "42804",
                "record type does not match variable",
            ));
        }
    }
    variable.value = value;
    Ok(())
}

impl Session {
    pub(super) fn record_block(
        &mut self,
        steps: Vec<BlockStep<'_>>,
        source: &[u8],
    ) -> Result<Reply, QueryError> {
        let own = self.active.is_none() && self.autocommit();
        if self.active.is_none() {
            self.begin()?;
        }
        let result = self.run_record_steps(steps, source);
        if own {
            self.transaction(if result.is_ok() {
                TransactionCommand::Commit
            } else {
                TransactionCommand::Rollback
            })?;
        }
        result.map(|()| Reply::Command("DO", None))
    }

    fn run_record_steps<'a>(&mut self, steps: Vec<BlockStep<'a>>, source: &[u8]) -> Result<(), QueryError> {
        let mut variables = HashMap::<&[u8], Variable<'a>>::new();
        for step in steps {
            match step {
                BlockStep::Declare { name, ty } => {
                    if ty != b"record" {
                        self.read_access(self.database.as_bytes())?
                            .table(TableReference {
                                database: None,
                                name: ty,
                            })?;
                    }
                    if variables.insert(name, Variable { ty, value: None }).is_some() {
                        return Err(QueryError::Syntax);
                    }
                }
                BlockStep::Fetch {
                    target,
                    source,
                    query,
                } => {
                    let row = self.fetch_record(query)?;
                    let value = match (row, source) {
                        (Some(row), Some(field)) => Some(row.get(field)?),
                        (row, None) => row,
                        _ => None,
                    };
                    assign(variables.get_mut(target).ok_or(QueryError::Syntax)?, value)?;
                }
                BlockStep::Assign {
                    target,
                    source,
                    field,
                } => {
                    let value = variables
                        .get(source)
                        .ok_or(QueryError::Syntax)?
                        .value
                        .as_ref()
                        .map(|row| row.get(field))
                        .transpose()?;
                    assign(variables.get_mut(target).ok_or(QueryError::Syntax)?, value)?;
                }
                BlockStep::Notice { message, arguments } => {
                    let mut args = arguments.into_iter();
                    let mut output = String::new();
                    let mut chars = std::str::from_utf8(message)
                        .map_err(|_| QueryError::Syntax)?
                        .chars()
                        .peekable();
                    while let Some(ch) = chars.next() {
                        if ch != '%' || chars.next_if_eq(&'%').is_some() {
                            output.push(ch);
                            continue;
                        }
                        let variable = variables
                            .get(args.next().ok_or(QueryError::Syntax)?)
                            .ok_or(QueryError::Syntax)?;
                        let text = variable.value.as_ref().map(Datum::render).transpose()?.flatten();
                        output.push_str(text.as_deref().unwrap_or("<NULL>"));
                    }
                    if args.next().is_some() {
                        return Err(QueryError::Syntax);
                    }
                    self.notices.push(output);
                }
                BlockStep::Alter(command) => {
                    let DdlStatement::ChangeColumn {
                        table,
                        column,
                        addition: None,
                        conditional: false,
                        ..
                    } = &command
                    else {
                        return Err(QueryError::Unsupported);
                    };
                    let relation = table.name;
                    let columns = self.record_schema(*table)?.0;
                    let slot = columns
                        .iter()
                        .position(|name| name == column)
                        .ok_or_else(|| QueryError::semantic("42703", "column does not exist"))?;
                    self.ddl(command, source, source)?;
                    for variable in variables.values_mut() {
                        if let Some(value) = &mut variable.value {
                            value.drop_field(relation, columns.len(), slot)?;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn record_schema(
        &self,
        target: TableReference<'_>,
    ) -> Result<(Vec<Vec<u8>>, HashMap<usize, Vec<u8>>), QueryError> {
        let database = self.database.as_bytes();
        let access = self.read_access(database)?;
        let table = self
            .instance
            .find_table(&access.snapshot, table_name(database, target)?)
            .map_err(QueryError::storage)?
            .ok_or(QueryError::UnknownTable)?;
        let parsed = parse(&table.definition, self.compile_settings())?;
        let Statement::Ddl {
            command: DdlStatement::CreateTable(create),
            ..
        } = parsed.classify::<QueryError>().map_err(QueryError::plan)?
        else {
            return Err(QueryError::InvalidRow);
        };
        let columns = create
            .bind_elements_for_storage::<QueryError>(true)
            .map_err(QueryError::plan)?
            .columns;
        Ok((
            columns.into_iter().map(|c| c.name).collect(),
            create
                .row_types()
                .map(|(slot, _, ty)| (slot, ty.to_vec()))
                .collect(),
        ))
    }

    fn fetch_record(&self, query: QuerySource<'_>) -> Result<Option<Datum>, QueryError> {
        let table = query.single_table().ok_or(QueryError::Unsupported)?;
        let (names, types) = self.record_schema(table)?;
        let access = self.read_access(self.database.as_bytes())?;
        let plan = compile_read(&access, query, false)?;
        let mut row = None;
        plan.execute(
            &[],
            &access,
            Default::default(),
            Default::default(),
            |mut batches| {
                row = batches
                    .next_batch(std::num::NonZeroUsize::MIN)?
                    .and_then(|mut batch| batch.pop());
                Ok(())
            },
        )?;
        Ok(row.map(|values| Datum::Row {
            relation: table.name.to_vec(),
            fields: names
                .into_iter()
                .zip(values)
                .enumerate()
                .map(|(i, (name, value))| {
                    (
                        name,
                        Datum::Field {
                            relation: types.get(&i).cloned(),
                            value,
                        },
                    )
                })
                .collect(),
        }))
    }
}
