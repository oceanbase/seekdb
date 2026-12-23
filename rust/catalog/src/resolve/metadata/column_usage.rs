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

//! information_schema.column_udt_usage. Resolve one level of domain
//! indirection before checking membership of the effective type owner.
use super::*;
use std::collections::BTreeMap;

// The projected name from each joined catalog input. Keep the order of
// the FROM list independent of the order of the SELECT list.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Input {
    Attribute,
    Relation,
    TableNamespace,
    DeclaredType,
    TypeNamespace,
    BaseType,
    BaseNamespace,
}
impl Input {
    fn column(self) -> (&'static str, &'static str) {
        match self {
            Self::Attribute => ("a", "attname"),
            Self::Relation => ("c", "relname"),
            Self::TableNamespace => ("nc", "nspname"),
            Self::DeclaredType => ("t", "typname"),
            Self::TypeNamespace => ("nt", "nspname"),
            Self::BaseType => ("bt", "typname"),
            Self::BaseNamespace => ("nbt", "nspname"),
        }
    }
    fn expression(self) -> String {
        let (relation, name) = self.column();
        format!("{relation}.{name}")
    }
    fn read<'a>(self, row: &Usage<'a>) -> Option<&'a str> {
        Some(match self {
            Self::Attribute => &row.attribute.attname,
            Self::Relation => &row.table.relname,
            Self::TableNamespace => row.table_schema,
            Self::DeclaredType => &row.ty.typname,
            Self::TypeNamespace => row.type_schema,
            Self::BaseType => &row.base?.0.typname,
            Self::BaseNamespace => row.base?.1,
        })
    }
}

enum Field {
    Database,
    Name(Input),
    Coalesce(Input, Input),
}

const COLUMNS: [Field; 7] = [
    Field::Database,
    Field::Coalesce(Input::BaseNamespace, Input::TypeNamespace),
    Field::Coalesce(Input::BaseType, Input::DeclaredType),
    Field::Database,
    Field::Name(Input::TableNamespace),
    Field::Name(Input::Relation),
    Field::Name(Input::Attribute),
];

struct Usage<'a> {
    database: &'a ScalarValue,
    table: &'a Class,
    attribute: &'a Attribute,
    ty: &'a TypeDefinition,
    type_schema: &'a str,
    table_schema: &'a str,
    base: Option<(&'a TypeDefinition, &'a str)>,
}
impl Field {
    fn read(&self, row: &Usage<'_>) -> ScalarValue {
        match self {
            Self::Database => row.database.clone(),
            Self::Name(input) => input.read(row).map_or(ScalarValue::NULL, text),
            Self::Coalesce(a, b) => a
                .read(row)
                .or_else(|| b.read(row))
                .map_or(ScalarValue::NULL, text),
        }
    }
    fn expression(&self) -> String {
        match self {
            Self::Database => "current_database()".to_owned(),
            Self::Name(input) => input.expression(),
            Self::Coalesce(a, b) => format!("COALESCE({}, {})", a.expression(), b.expression()),
        }
    }
}

impl SystemView {
    fn identifier_projection(self) -> Option<&'static [Field]> {
        match self {
            Self::InfoColumnUdtUsage => Some(&COLUMNS),
            _ => None,
        }
    }
    pub fn source_aliases(self) -> Option<Vec<&'static str>> {
        let mut inputs = std::collections::BTreeSet::new();
        for field in self.identifier_projection()? {
            match *field {
                Field::Database => (),
                Field::Name(input) => {
                    inputs.insert(input);
                }
                Field::Coalesce(a, b) => inputs.extend([a, b]),
            }
        }
        Some(inputs.into_iter().map(|i| i.column().0).collect())
    }
    pub fn source_expression(self, column: u64) -> Option<String> {
        let index = usize::try_from(column.checked_sub(1)?).ok()?;
        let expression = self.identifier_projection()?.get(index)?.expression();
        Some(format!("({expression})::information_schema.sql_identifier"))
    }
}

impl Resolver<'_, '_> {
    pub(super) fn column_udt_usage(
        self,
        role: Oid,
        database: ScalarValue,
    ) -> Result<Vec<Vec<ScalarValue>>> {
        let schemas = self
            .reader
            .all::<Namespace>()?
            .into_iter()
            .map(|s| (s.oid, s.nspname))
            .collect::<BTreeMap<_, _>>();
        let types = self
            .reader
            .all::<TypeDefinition>()?
            .into_iter()
            .map(|t| (t.oid, t))
            .collect::<BTreeMap<_, _>>();
        let mut permissions = BTreeMap::new();
        let mut rows = vec![];
        for table in self.reader.all::<Class>()? {
            if !matches!(table.relkind.as_str(), "r" | "p" | "v" | "f") {
                continue;
            }
            let Some(table_schema) = schemas.get(&table.relnamespace) else {
                continue;
            };
            for a in self.reader.attributes(table.oid)? {
                if a.attnum <= 0 || a.attisdropped != 0 {
                    continue;
                }
                let Some(ty) = types.get(&a.atttypid) else {
                    continue;
                };
                let Some(schema) = schemas.get(&ty.typnamespace) else {
                    continue;
                };
                let base = if ty.typtype == "d" {
                    types
                        .get(&ty.typbasetype)
                        .and_then(|base| Some((base, schemas.get(&base.typnamespace)?.as_str())))
                } else {
                    None
                };
                let owner = base.map_or(ty.typowner, |(b, _)| b.typowner);
                let allowed = match permissions.entry(owner) {
                    std::collections::btree_map::Entry::Vacant(slot) => {
                        *slot.insert(self.has_role_id(role, owner, "USAGE")?)
                    }
                    std::collections::btree_map::Entry::Occupied(slot) => *slot.get(),
                };
                if !allowed {
                    continue;
                }
                let row = Usage {
                    database: &database,
                    table: &table,
                    attribute: &a,
                    ty,
                    type_schema: schema,
                    base,
                    table_schema,
                };
                rows.push(COLUMNS.iter().map(|f| f.read(&row)).collect());
            }
        }
        Ok(rows)
    }
}
