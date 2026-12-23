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

//! Domain and check-constraint views use the declared type, including
//! its own modifier and owner, even if its parent is another domain.
use super::*;
use sql_types::postgres::acl::Privileges;

impl Resolver<'_, '_> {
    pub(super) fn domain_metadata(
        self,
        view: SystemView,
        role: Oid,
        database: ScalarValue,
    ) -> Result<Vec<Vec<ScalarValue>>> {
        let reader = self.reader;
        let schema = |id| -> Result<_> { Ok(text(reader.require::<Namespace>(id)?.nspname)) };
        let mut rows = Vec::new();
        if view == SystemView::InfoCheckConstraints {
            for check in reader.all::<Constraint>()? {
                if !matches!(check.contype.as_str(), "c" | "n") {
                    continue;
                }
                let domain = check.contypid != Oid::INVALID;
                let owner = if domain {
                    reader.require::<TypeDefinition>(check.contypid)?.typowner
                } else {
                    reader.require::<Class>(check.conrelid)?.relowner
                };
                if !self.has_role_id(role, owner, "USAGE")? {
                    continue;
                }
                let clause = if check.contype == "n" {
                    let field = if domain {
                        String::from("VALUE")
                    } else {
                        let fields = crate::foreign_key::numbers(&check.conkey)?;
                        let number = fields.first().ok_or(Error::InvalidCatalog)?;
                        reader
                            .require::<Attribute>((i64::from(check.conrelid) << 16) | *number)?
                            .attname
                    };
                    format!("{field} IS NOT NULL")
                } else if domain {
                    self.render_domain_check(&reader.domain_check(&check)?, false)?
                } else {
                    self.render_expression(
                        check.conrelid,
                        &reader.check_expression(&check)?.0,
                        false,
                    )?
                };
                rows.push(vec![
                    database.clone(),
                    schema(check.connamespace)?,
                    text(check.conname),
                    text(clause),
                ]);
            }
            return Ok(rows);
        }

        let mut columns = std::collections::BTreeMap::<Oid, Vec<_>>::new();
        if view == SystemView::InfoColumnDomainUsage {
            for table in reader.all::<Class>()? {
                if !matches!(table.relkind.as_str(), "r" | "p" | "v" | "f") {
                    continue;
                }
                for a in reader.attributes(table.oid)? {
                    if a.attisdropped != 0 || a.attnum <= 0 || a.atttypid.is_builtin() {
                        continue;
                    }
                    columns.entry(a.atttypid).or_default().push((
                        table.relnamespace,
                        text(&table.relname),
                        text(a.attname),
                    ));
                }
            }
        }
        let yes = |value| text(if value { "YES" } else { "NO" });
        for domain in reader.all::<TypeDefinition>()? {
            if domain.typtype != "d" {
                continue;
            }
            if !self.has_role_id(role, domain.typowner, "USAGE")?
                && (view == SystemView::InfoColumnDomainUsage
                    || !reader.has_acl(&domain, role, Privileges::USAGE, Default::default())?)
            {
                continue;
            }
            let ns = schema(domain.typnamespace)?;
            let name = text(&domain.typname);
            match view {
                SystemView::InfoColumnDomainUsage => {
                    for (id, table, field) in columns.remove(&domain.oid).unwrap_or_default() {
                        rows.push(vec![
                            database.clone(),
                            ns.clone(),
                            name.clone(),
                            database.clone(),
                            schema(id)?,
                            table,
                            field,
                        ]);
                    }
                }
                SystemView::InfoDomainConstraints => {
                    for check in reader.children::<Constraint>(Oid(2666), domain.oid)? {
                        rows.push(vec![
                            database.clone(),
                            schema(check.connamespace)?,
                            text(check.conname),
                            database.clone(),
                            ns.clone(),
                            name.clone(),
                            yes(check.condeferrable != 0),
                            yes(check.condeferred != 0),
                        ]);
                    }
                }
                SystemView::InfoDomains => {
                    let base = reader.require::<TypeDefinition>(domain.typbasetype)?;
                    let label = if domain.typelem != Oid::INVALID && domain.typlen == -1 {
                        text("ARRAY")
                    } else if base.typnamespace == Oid(11) {
                        text(self.format_type(base.oid, None)?)
                    } else {
                        text("USER-DEFINED")
                    };
                    let null = ScalarValue::NULL;
                    let collation = match domain.typcollation {
                        Oid::INVALID | Oid::DEFAULT_COLLATION => {
                            [null.clone(), null.clone(), null.clone()]
                        }
                        oid => {
                            let col = reader.require::<Collation>(oid)?;
                            [
                                database.clone(),
                                schema(col.collnamespace)?,
                                text(col.collname),
                            ]
                        }
                    };
                    let mut row = vec![database.clone(), ns, name, label];
                    let (length, octets) = character_lengths(base.oid, domain.typtypmod);
                    row.extend([length, octets, null.clone(), null.clone(), null.clone()]);
                    row.extend(collation);
                    row.extend(precision(base.oid, domain.typtypmod));
                    row.extend([
                        domain.typdefault.map_or(null.clone(), text),
                        database.clone(),
                        schema(base.typnamespace)?,
                        text(base.typname),
                        null.clone(),
                        null.clone(),
                        null.clone(),
                        null,
                        text("1"),
                    ]);
                    rows.push(row);
                }
                _ => return Err(Error::InvalidCatalog),
            }
        }
        Ok(rows)
    }
}

fn character_lengths(ty: Oid, modifier: i64) -> (ScalarValue, ScalarValue) {
    let int = ScalarValue::bigint;
    let null = ScalarValue::NULL;
    match ty {
        Oid::BPCHAR | Oid::VARCHAR if modifier >= 4 => (int(modifier - 4), int((modifier - 4) * 4)),
        Oid::BPCHAR | Oid::VARCHAR | Oid::TEXT => (null, int(1 << 30)),
        Oid::BIT | Oid::VARBIT if modifier >= 0 => (int(modifier), null),
        _ => (null.clone(), null),
    }
}

fn precision(ty: Oid, modifier: i64) -> [ScalarValue; 6] {
    let int = ScalarValue::bigint;
    let mut fields = std::array::from_fn(|_| ScalarValue::NULL);
    match ty {
        Oid::INT2 | Oid::INT4 | Oid::INT8 => {
            fields[0] = int(i64::from(ty.len_bytes()) * 8);
            fields[1] = int(2);
            fields[2] = int(0);
        }
        Oid::FLOAT4 | Oid::FLOAT8 => {
            fields[0] = int(if ty == Oid::FLOAT4 { 24 } else { 53 });
            fields[1] = int(2);
        }
        Oid::NUMERIC => {
            fields[1] = int(10);
            if modifier >= 4 {
                fields[0] = int((modifier - 4) >> 16);
                fields[2] = int((modifier - 4) & 0xffff);
            }
        }
        Oid::DATE => fields[3] = int(0),
        Oid::TIME | Oid::TIME_WITH_TIME_ZONE | Oid::TIMESTAMP | Oid::TIMESTAMPTZ => {
            fields[3] = int(if modifier < 0 { 6 } else { modifier });
        }
        Oid::INTERVAL => {
            use sql_types::postgres::interval::Range;
            if let Some((range, scale)) = Range::decode(modifier as i32) {
                fields[3] = int(i64::from(scale.unwrap_or(6)));
                if let Some(label) = range.typmod(None).and_then(Range::declaration) {
                    if let Some(unit) = label.strip_prefix("interval ") {
                        fields[4] = text(unit.to_uppercase());
                    }
                }
            }
        }
        _ => {}
    }
    fields
}
