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

use super::*;
use sql_types::postgres::acl::Privileges;
use std::collections::{BTreeMap, BTreeSet};

struct RoutineCatalog<'s, 'p> {
    resolver: Resolver<'s, 'p>,
    database: ScalarValue,
    schemas: BTreeMap<Oid, String>,
    types: BTreeMap<Oid, TypeDefinition>,
    languages: BTreeMap<Oid, String>,
    role: Oid,
}

fn specific_name(proc: &Proc) -> String {
    let suffix = format!("_{}", proc.oid.0);
    let mut name = proc.proname.clone();
    name.truncate(name.floor_char_boundary(63 - suffix.len()));
    name.push_str(&suffix);
    name
}

impl Resolver<'_, '_> {
    pub(super) fn routine_metadata(
        self,
        view: SystemView,
        role: Oid,
        database: ScalarValue,
    ) -> Result<Vec<Vec<ScalarValue>>> {
        let reader = self.reader;
        let mut data = RoutineCatalog {
            resolver: self,
            database,
            role,
            schemas: reader
                .all::<Namespace>()?
                .into_iter()
                .map(|n| (n.oid, n.nspname))
                .collect(),
            types: BTreeMap::new(),
            languages: BTreeMap::new(),
        };
        if !matches!(view, SystemView::InfoRoutines | SystemView::InfoParameters) {
            return data.usage(view);
        }
        data.types = reader
            .all::<TypeDefinition>()?
            .into_iter()
            .map(|t| (t.oid, t))
            .collect();
        data.languages = reader
            .all::<Language>()?
            .into_iter()
            .map(|l| (l.oid, l.lanname))
            .collect();
        let mut rows = Vec::new();
        let mut roles = BTreeMap::new();
        for proc in reader.all::<Proc>()?.into_iter().filter(is_routine) {
            let owner = match roles.entry(proc.proowner) {
                std::collections::btree_map::Entry::Occupied(entry) => *entry.get(),
                std::collections::btree_map::Entry::Vacant(entry) => {
                    *entry.insert(reader.role_privilege(role, proc.proowner, "USAGE")?)
                }
            };
            if !owner
                && proc.proacl.is_some()
                && !reader.has_acl(&proc, role, Privileges::EXECUTE, Default::default())?
            {
                continue;
            }
            if view == SystemView::InfoRoutines {
                rows.push(data.routine(&proc, owner)?);
            } else {
                data.parameters(&proc, owner, &mut rows)?;
            }
        }
        Ok(rows)
    }
}

fn is_routine(proc: &Proc) -> bool {
    matches!(
        proc.prokind,
        ProcedureKind::Function | ProcedureKind::Procedure
    )
}

impl RoutineCatalog<'_, '_> {
    fn schema(&self, oid: Oid) -> Result<ScalarValue> {
        self.schemas
            .get(&oid)
            .map(text)
            .ok_or(Error::InvalidCatalog)
    }

    fn specific(&self, proc: &Proc) -> Result<[ScalarValue; 3]> {
        Ok([
            self.database.clone(),
            self.schema(proc.pronamespace)?,
            text(specific_name(proc)),
        ])
    }

    fn result_type(&self, oid: Oid) -> Result<[ScalarValue; 3]> {
        let ty = self.types.get(&oid).ok_or(Error::InvalidCatalog)?;
        let label = if ty.typelem != Oid::INVALID && ty.typlen == -1 {
            text("ARRAY")
        } else if ty.typnamespace == Oid(11) {
            text(self.resolver.format_type(oid, None)?)
        } else {
            text("USER-DEFINED")
        };
        Ok([label, self.schema(ty.typnamespace)?, text(&ty.typname)])
    }

    fn parameters(&self, proc: &Proc, owner: bool, rows: &mut Vec<Vec<ScalarValue>>) -> Result<()> {
        let (modes, types) = match proc.parameter_modes()? {
            Some(fields) => fields,
            None => {
                let types = proc
                    .proargtypes
                    .split_ascii_whitespace()
                    .map(|arg| arg.parse().map(Oid).map_err(|_| Error::InvalidCatalog))
                    .collect::<Result<Vec<_>>>()?;
                (vec!["i".to_owned(); types.len()], types)
            }
        };
        let names = proc
            .proargnames
            .as_deref()
            .map(|s| sql_types::postgres::decode_text_array(s).ok_or(Error::InvalidCatalog))
            .transpose()?
            .unwrap_or_default();
        let defaults = if owner {
            self.resolver.parameter_defaults(proc)?.0
        } else {
            Vec::new()
        };
        let mut input = 0usize;
        let first = proc.pronargs as usize - defaults.len();
        let specific = self.specific(proc)?;
        for (i, (mode, oid)) in modes.iter().zip(types).enumerate() {
            let mode = match mode.as_str() {
                "i" | "v" => "IN",
                "o" | "t" => "OUT",
                "b" => "INOUT",
                _ => return Err(Error::InvalidCatalog),
            };
            let default = if mode == "OUT" {
                None
            } else {
                let value = input.checked_sub(first).and_then(|n| defaults.get(n));
                input += 1;
                value
            };
            let [label, schema, name] = self.result_type(oid)?;
            let position = i32::try_from(i + 1).map_err(|_| Error::InvalidCatalog)?;
            let mut row = vec![ScalarValue::NULL; SystemView::InfoParameters.fields().len()];
            row[..3].clone_from_slice(&specific);
            row[3] = ScalarValue::integer(position);
            row[4] = text(mode);
            row[5] = text("NO");
            row[6] = text("NO");
            row[7] = names
                .get(i)
                .filter(|s| !s.is_empty())
                .map_or(ScalarValue::NULL, text);
            row[8] = label;
            row[23] = self.database.clone();
            row[24] = schema;
            row[25] = name;
            row[30] = text(position.to_string());
            if let Some(value) = default {
                row[31] = text(self.resolver.render_function_expression(value, &[], 0)?);
            }
            rows.push(row);
        }
        Ok(())
    }

    fn routine(&self, proc: &Proc, owner: bool) -> Result<Vec<ScalarValue>> {
        let mut row = vec![ScalarValue::NULL; SystemView::InfoRoutines.fields().len()];
        let specific = self.specific(proc)?;
        row[..3].clone_from_slice(&specific);
        row[3] = self.database.clone();
        row[4] = self.schema(proc.pronamespace)?;
        row[5] = text(&proc.proname);
        row[6] = match proc.prokind {
            ProcedureKind::Function => text("FUNCTION"),
            ProcedureKind::Procedure => text("PROCEDURE"),
            _ => ScalarValue::NULL,
        };
        if proc.prokind != ProcedureKind::Procedure {
            let [label, schema, name] = self.result_type(proc.prorettype)?;
            row[13] = label;
            row[28] = self.database.clone();
            row[29] = schema;
            row[30] = name;
            row[35] = text("0");
            row[43] = text(if proc.proisstrict != 0 { "YES" } else { "NO" });
        }
        let language = self
            .languages
            .get(&proc.prolang)
            .ok_or(Error::InvalidCatalog)?;
        row[36] = text(if language == "sql" { "SQL" } else { "EXTERNAL" });
        if owner {
            row[37] = text(&proc.prosrc);
        }
        if language == "c" {
            row[38] = text(&proc.prosrc);
        }
        row[39] = text(language.to_ascii_uppercase());
        row[40] = text("GENERAL");
        row[41] = text(if proc.provolatile == Volatility::Immutable {
            "YES"
        } else {
            "NO"
        });
        row[42] = text("MODIFIES");
        row[45] = text("YES");
        row[46] = ScalarValue::integer(0);
        row[49] = text(if proc.prosecdef != 0 {
            "DEFINER"
        } else {
            "INVOKER"
        });
        row[53] = text("NO");
        row[57] = text("NO");
        Ok(row)
    }

    fn usage(&self, view: SystemView) -> Result<Vec<Vec<ScalarValue>>> {
        use SystemView::*;
        let reader = self.resolver.reader;
        let mut seen = BTreeSet::new();
        let mut rows = Vec::new();
        for dep in reader.all::<Dependency>()? {
            if dep.classid != Proc::DEF.oid || dep.deptype != "n" {
                continue;
            }
            let proc = reader.require::<Proc>(dep.objid)?;
            if !is_routine(&proc) {
                continue;
            }
            let mut row = if view == InfoRoutineRoutineUsage {
                if dep.refclassid != Proc::DEF.oid {
                    continue;
                }
                let target = reader.require::<Proc>(dep.refobjid)?;
                if !is_routine(&target)
                    || !reader.role_privilege(self.role, target.proowner, "USAGE")?
                {
                    continue;
                }
                let mut row = self.specific(&proc)?.to_vec();
                row.extend(self.specific(&target)?);
                row
            } else {
                if dep.refclassid != Class::DEF.oid {
                    continue;
                }
                let table = reader.require::<Class>(dep.refobjid)?;
                match view {
                    InfoRoutineSequenceUsage if table.relkind == "S" => (),
                    InfoRoutineTableUsage | InfoRoutineColumnUsage
                        if matches!(table.relkind.as_str(), "r" | "v" | "f" | "p") => {}
                    _ => continue,
                }
                if !reader.role_privilege(self.role, table.relowner, "USAGE")? {
                    continue;
                }
                let mut row = self.specific(&proc)?.to_vec();
                row.extend([
                    self.database.clone(),
                    self.schema(proc.pronamespace)?,
                    text(proc.proname),
                    self.database.clone(),
                    self.schema(table.relnamespace)?,
                    text(table.relname),
                ]);
                row
            };
            let column = if view == InfoRoutineColumnUsage {
                if dep.refobjsubid == 0 {
                    continue;
                }
                let Some(attr) = reader
                    .attributes(dep.refobjid)?
                    .into_iter()
                    .find(|a| a.attnum == dep.refobjsubid)
                else {
                    continue;
                };
                row.push(text(attr.attname));
                dep.refobjsubid
            } else {
                0
            };
            if seen.insert((dep.objid, dep.refobjid, column)) {
                rows.push(row);
            }
        }
        Ok(rows)
    }
}
