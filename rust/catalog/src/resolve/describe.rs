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

//! Catalog inspection on the statement snapshot, with the caller's search path.
use super::*;

// A clustered index or a logical TOAST relation shares storage with
// its owner. Its OID reserves a distinct address in the same allocation
// space as local tablet numbers, even though it owns no independent root.
fn mapped_node(class: &Class) -> Option<Oid> {
    (class.relfilenode.0 == 0 && matches!(class.relkind.as_str(), "i" | "t")).then_some(class.oid)
}

impl Resolver<'_, '_> {
    pub fn namespace_oid(self, name: &str) -> Result<Option<Oid>> {
        self.reader.namespace(name)
    }

    pub fn ancestors(self, oid: Oid) -> Result<Vec<Oid>> {
        let Some(class) = self.reader.get::<Class>(oid)? else { return Ok(Vec::new()) };
        if class.relispartition == 0 && !matches!(class.relkind.as_str(), "p" | "I") {
            return Ok(Vec::new());
        }
        let mut path = vec![oid];
        path.extend(self.reader.partition_parents(&class)?.into_iter().map(|p| p.oid));
        Ok(path)
    }

    pub fn publishable(self, oid: Oid) -> Result<Option<bool>> {
        Ok(self.reader.get::<Class>(oid)?.map(|c| matches!(c.relkind.as_str(), "r" | "p" | "S") && oid >= Oid(FIRST) && c.relpersistence == "p"))
    }

    pub fn object_name(self, kind: Builtin, oid: Oid) -> Result<String> {
        if oid == Oid::INVALID { return Ok("-".into()); }
        match kind {
            Builtin::Regproc => self.procedure_label(oid),
            Builtin::Regtype => {
                if Builtin::from_oid(oid).is_none() && self.reader.get::<Type>(oid)?.is_none() {
                    return Ok(oid.to_string());
                }
                self.format_type(oid, None)
            }
            Builtin::Regnamespace => Ok(self.reader.get::<Namespace>(oid)?
                .map_or_else(|| oid.to_string(), |n| identifier(&n.nspname))),
            Builtin::Regclass => Ok(self.relation_label(oid)?.unwrap_or_else(|| oid.to_string())),
            _ => Err(Error::WrongObjectType),
        }
    }

    pub fn role_id(self, name: &str) -> Result<Oid> {
        self.reader.role_id(name)
    }

    pub fn user_name(self, oid: Oid) -> Result<String> {
        Ok(self
            .reader
            .get::<Role>(oid)?
            .map_or_else(|| format!("unknown (OID={oid})"), |role| role.rolname))
    }

    pub fn table_visible(self, oid: Oid) -> Result<Option<bool>> {
        let Some(class) = self.reader.get::<Class>(oid)? else {
            return Ok(None);
        };
        let first = self.relation(TableName {
            schema: "",
            table: &class.relname,
        })?;
        Ok(Some(first.is_some_and(|r| r.oid() == oid)))
    }

    pub fn function_visible(self, oid: Oid) -> Result<Option<bool>> {
        let Some(p) = self.reader.get::<Proc>(oid)? else { return Ok(None) };
        Ok(Some(self.visible_function(&p)?))
    }

    pub fn function_result(self, oid: Oid) -> Result<Option<String>> {
        let Some(p) = self.reader.get::<Proc>(oid)? else { return Ok(None) };
        let ty = self.format_type(p.prorettype, None)?;
        Ok(Some(if p.proretset != 0 { format!("SETOF {ty}") } else { ty }))
    }

    pub fn function_arguments(self, oid: Oid) -> Result<Option<String>> {
        let Some(p) = self.reader.get::<Proc>(oid)? else { return Ok(None) };
        let names = p.argument_names()?;
        let fields = match (!p.user_defined()).then(|| function_row(p.clone())).transpose()?.map(|p| p.implementation) {
            Some(sql_types::postgres::routines::Implementation::Session(f)) => f.output_fields(),
            _ => &[],
        };
        let mut args = Vec::new();
        for arg in p.proargtypes.split_ascii_whitespace() {
            let id = arg.parse().map_err(|_| Error::InvalidCatalog)?;
            let ty = self.format_type(Oid(id), None)?;
            args.push(match names.get(args.len()).filter(|n| !n.is_empty()) {
                Some(n) => format!("{} {ty}", identifier::quote(n.clone())),
                None => ty,
            });
        }
        for (name, ty) in fields {
            args.push(format!("OUT {name} {}", ty.display_name()));
        }
        Ok(Some(args.join(", ")))
    }

    pub fn description(self, object: Oid, class: Option<&str>, column: i64) -> Result<Option<String>> {
        let Some(class) = class else {
            return Ok(self.reader.children::<Description>(Oid(2675),object)?.into_iter()
                .find(|d| d.objoid == object && d.objsubid == 0).map(|d| d.description));
        };
        let Some(relation) = self.relation(TableName { schema: "pg_catalog", table: class })? else {
            return Ok(None);
        };
        let mut key = pair(object, i64::from(relation.oid()));
        key.extend_from_slice(&column.to_be_bytes());
        Ok(self.reader.lookup::<Description>(Oid(2675), &key)?.map(|d| d.description))
    }

    pub fn relation_filenode(self, relation: Oid) -> Result<Option<Oid>> {
        Ok(self.reader.get::<Class>(relation)?
            .and_then(|c| if c.relfilenode.0 != 0 {
                Some(Oid(c.relfilenode.0))
            } else {
                mapped_node(&c)
            }))
    }

    pub fn filenode_relation(self, space: Oid, node: Oid) -> Result<Option<Oid>> {
        // pg_default may be named by OID or by the database-default sentinel.
        let space = if space == Oid(1663) { Oid::INVALID } else { space };
        if let Some(oid) = self.reader.filenode_relation(space, node)? {
            return Ok(Some(oid));
        }
        Ok(self.reader.get::<Class>(node)?
            .filter(|c| c.reltablespace == space && c.relpersistence != "t")
            .and_then(|c| mapped_node(&c)))
    }

    pub fn table_size(self, oid: Oid) -> Result<Option<u64>> {
        let Some(class) = self.reader.get::<Class>(oid)? else { return Ok(None) };
        if class.relfilenode.0 == 0 { return Ok(Some(0)); }
        let db = if class.relisshared != 0 { GLOBAL } else { self.reader.db };
        Ok(Some(self.reader.snapshot.sstable_bytes(class.root(db)?)?))
    }

    pub fn type_visible(self, oid: Oid) -> Result<Option<bool>> {
        let Some(ty) = self.reader.get::<Type>(oid)? else {
            return Ok(None);
        };
        Ok(Some(self.type_oid(None, &ty.typname)? == Some(oid)))
    }

    pub fn format_type(self, oid: Oid, typmod: Option<i32>) -> Result<String> {
        if let Some(ty) = Builtin::from_oid(oid) {
            let m = typmod.unwrap_or(-1);
            return Ok(match ty {
                Builtin::Bpchar if typmod == Some(-1) => "bpchar".into(),
                Builtin::Varchar | Builtin::Bpchar if m >= 4 => {
                    format!("{}({})", ty.display_name(), m - 4)
                }
                Builtin::Numeric if m >= 4 => {
                    let precision = (m - 4) >> 16;
                    let scale = (((m - 4) & 2047) ^ 1024) - 1024;
                    format!("numeric({precision},{scale})")
                }
                Builtin::Timestamp if m >= 0 => format!("timestamp({m}) without time zone"),
                Builtin::TimestampTz if m >= 0 => format!("timestamp({m}) with time zone"),
                _ => ty.display_name().into(),
            });
        }
        let Some(ty) = self.reader.get::<Type>(oid)? else {
            return Ok("???".into());
        };
        if ty.typelem != Oid::INVALID {
            let element = self.reader.require::<Type>(ty.typelem)?;
            if element.typarray != oid || element.typelem != Oid::INVALID {
                return Err(Error::InvalidCatalog);
            }
            return Ok(format!("{}[]", self.format_type(ty.typelem, typmod)?));
        }
        let name = identifier(&ty.typname);
        if self.type_visible(oid)? == Some(true) {
            Ok(name)
        } else {
            let namespace = self.reader.require::<Namespace>(ty.typnamespace)?;
            Ok(format!("{}.{name}", identifier(&namespace.nspname)))
        }
    }
}

fn identifier(name: &str) -> String {
    if name.starts_with(|c: char| c.is_ascii_lowercase() || c == '_')
        && name
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
    {
        name.to_owned()
    } else {
        format!("\"{}\"", name.replace('"', "\"\""))
    }
}

impl Resolver<'_, '_> {
    pub fn expression_definition(self, node: &str, relation: Oid) -> Result<Option<String>> {
        if node.is_empty() {
            return Ok(None);
        }
        if relation != Oid::INVALID {
            let Some(class) = self.reader.get::<Class>(relation)? else { return Ok(None) };
            if class.relkind == "p" {
                let table = self.reader.require::<Partitioned>(relation)?;
                if table.partexprs.as_deref() == Some(node) {
                    let (exprs, _) = query::codec::decode_expressions(relation, node.as_bytes(), &self)
                        .map_err(|_| Error::InvalidCatalog)?;
                    return Ok(Some(self.render_expressions(relation, &exprs)?.join(", ")));
                }
            }
            if class.relpartbound.as_deref() == Some(node) {
                return self.partition_bound(&class).map(Some);
            }
        }
        let value = query::codec::decode_default(node.as_bytes(), &self)
            .or_else(|_| self.generation_expression(relation, node.as_bytes()))?;
        Ok(self.render_expressions(relation, &[value])?.pop())
    }

    pub fn statistics_columns(self, oid: Oid) -> Result<Option<String>> {
        let Some(stats) = self.reader.get::<Statistics>(oid)? else { return Ok(None) };
        Ok(Some(self.key_names(stats.stxrelid, &stats.stxkeys)?.join(", ")))
    }

    fn render_expression(self, owner: Oid, expr: &query::Expr, pretty: bool) -> Result<String> {
        let text = self.render_row(owner, std::slice::from_ref(expr), pretty)?
            .pop().ok_or(Error::InvalidCatalog)?;
        let operator = matches!(expr, query::Expr::Call {
            function: query::Function::Procedure(proc), ..
        } if proc.operator.is_some());
        if pretty && (operator || matches!(expr, query::Expr::Predicate(_) | query::Expr::Arithmetic(_))) {
            if let Some(body) = text.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
                return Ok(body.to_owned());
            }
        }
        Ok(text)
    }

    fn index_keys(self, index: &IndexEntry, pretty: bool) -> Result<Vec<String>> {
        let Some(node) = &index.indexprs else {
            return self.key_names(index.indrelid, &index.indkey);
        };
        let (values, _) = query::codec::decode_expressions(index.indrelid, node.as_bytes(), &self)
            .map_err(|_| Error::InvalidCatalog)?;
        let mut expressions = values.iter();
        index.indkey.split_ascii_whitespace().map(|key| {
            if key == "0" {
                let expr = expressions.next().ok_or(Error::InvalidCatalog)?;
                self.render_expression(index.indrelid, expr, pretty).map(|sql| format!("({sql})"))
            } else {
                self.key_names(index.indrelid, key)?.pop().ok_or(Error::InvalidCatalog)
            }
        }).collect()
    }

    fn key_names(self, relation: Oid, keys: &str) -> Result<Vec<String>> {
        keys.split_ascii_whitespace()
            .map(|key| {
                let n = key.parse::<u16>().map_err(|_| Error::InvalidCatalog)?;
                let column = self.reader.require::<Attribute>((i64::from(relation) << 16) | i64::from(n))?;
                Ok(identifier(&column.attname))
            })
            .collect()
    }

    pub fn index_definition(self, oid: Oid, column: i64, pretty: bool) -> Result<Option<String>> {
        let Some(index) = self.reader.get::<IndexEntry>(oid)? else {
            return Ok(None);
        };
        let keys = self.index_keys(&index, pretty)?;
        if column != 0 {
            let key = usize::try_from(column)
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|n| keys.get(n));
            return Ok(Some(key.cloned().unwrap_or_default()));
        }
        let class = self.reader.require::<Class>(oid)?;
        let base = self.reader.require::<Class>(index.indrelid)?;
        let ns = self.reader.require::<Namespace>(base.relnamespace)?;
        let method = self.reader.require::<AccessMethod>(class.relam)?;
        let unique = if index.indisunique != 0 {
            "UNIQUE "
        } else {
            ""
        };
        let predicate = match index.indpred.as_deref() {
            Some(data) => {
                let expr = self.generation_expression(index.indrelid, data.as_bytes())?;
                format!(" WHERE {}", self.render_expression(index.indrelid, &expr, pretty)?)
            }
            None => String::new(),
        };
        let table = if pretty {
            self.relation_label(base.oid)?.ok_or(Error::InvalidCatalog)?
        } else {
            format!("{}.{}", identifier(&ns.nspname), identifier(&base.relname))
        };
        let only = if base.relkind == "p" { "ONLY " } else { "" };
        Ok(Some(format!(
            "CREATE {unique}INDEX {} ON {only}{table} USING {} ({}){predicate}",
            identifier(&class.relname),
            identifier(&method.amname),
            keys.join(", ")
        )))
    }

    pub fn trigger_definition(self, oid: Oid, pretty: bool) -> Result<Option<String>> {
        use super::identifier::quote;
        let Some(t) = self.reader.get::<Trigger>(oid)? else { return Ok(None) };
        let relation = |oid| self.relation_label(oid)?.ok_or(Error::InvalidCatalog);
        let on = if pretty {
            relation(t.tgrelid)?
        } else {
            let class = self.reader.require::<Class>(t.tgrelid)?;
            let ns = self.reader.require::<Namespace>(class.relnamespace)?;
            format!("{}.{}", quote(ns.nspname), quote(class.relname))
        };
        let constraint = t.tgconstraint != Oid::INVALID;
        let kind = if constraint { "CONSTRAINT " } else { "" };
        let timing = if t.tgtype & 2 != 0 { "BEFORE" } else { "AFTER" };
        let event = [(4, "INSERT"), (8, "DELETE"), (16, "UPDATE")].into_iter()
            .filter_map(|(bit, label)| (t.tgtype & bit != 0).then_some(label))
            .collect::<Vec<_>>().join(" OR ");
        if event.is_empty() { return Err(Error::InvalidCatalog); }
        let mut sql = format!("CREATE {kind}TRIGGER {} {timing} {event} ON {on}", quote(t.tgname));
        if constraint {
            if t.tgconstrrelid != Oid::INVALID {
                sql.push_str(&format!(" FROM {}", relation(t.tgconstrrelid)?));
            }
            if t.tgdeferrable == 0 { sql.push_str(" NOT"); }
            sql.push_str(" DEFERRABLE INITIALLY ");
            sql.push_str(if t.tginitdeferred != 0 { "DEFERRED" } else { "IMMEDIATE" });
        }
        if let Some(alias) = t.tgoldtable {
            sql.push_str(&format!(" REFERENCING OLD TABLE AS {}", quote(alias)));
        }
        let each = if t.tgtype & 1 != 0 { "ROW" } else { "STATEMENT" };
        let args = std::str::from_utf8(&t.tgargs).map_err(|_| Error::InvalidCatalog)?
            .split_terminator('\0').map(|s| format!("'{}'", s.replace('\'', "''")))
            .collect::<Vec<_>>().join(", ");
        sql.push_str(&format!(" FOR EACH {each} EXECUTE FUNCTION {}({args})", self.function_label(t.tgfoid)?));
        Ok(Some(sql))
    }

    pub fn constraint_definition(self, oid: Oid, pretty: bool) -> Result<Option<String>> {
        let Some(c) = self.reader.get::<Constraint>(oid)? else {
            return Ok(None);
        };
        let definition = match c.contype.as_str() {
            "x" => {
                let index = self.reader.require::<IndexEntry>(c.conindid)?;
                let keys = self.index_keys(&index, pretty)?.into_iter()
                    .map(|s| format!("{s} WITH =")).collect::<Vec<_>>().join(", ");
                let mut text = format!("EXCLUDE USING btree ({keys})");
                if let Some(bytes) = index.indpred {
                    let expr = self.generation_expression(index.indrelid, bytes.as_bytes())?;
                    let condition = self.render_expression(index.indrelid, &expr, pretty)?;
                    text.push_str(&format!(" WHERE ({condition})"));
                }
                text
            }
            "c" if c.contypid != Oid::INVALID => {
                let expr = self.reader.domain_check(&c)?;
                format!("CHECK ({})", self.render_domain_check(&expr)?)
            }
            "c" => {
                let (expr, _) = self.reader.check_expression(&c)?;
                let condition = self.render_expression(c.conrelid, &expr, pretty)?;
                let suffix = if c.conenforced == 0 { " NOT ENFORCED" } else if c.convalidated != 0 { "" } else { " NOT VALID" };
                let inheritance = if c.connoinherit != 0 { " NO INHERIT" } else { "" };
                format!("CHECK ({condition}){inheritance}{suffix}")
            }
            "f" => {
                let names = |rel, array: &str| -> Result<String> {
                    let nums = crate::foreign_key::numbers(array)?.into_iter().map(|n| n.to_string()).collect::<Vec<_>>().join(" ");
                    Ok(self.key_names(rel, &nums)?.join(", "))
                };
                let parent = self.relation_label(c.confrelid)?.ok_or(Error::InvalidCatalog)?;
                let columns = names(c.conrelid, &c.conkey)?;
                let target = names(c.confrelid, c.confkey.as_deref().ok_or(Error::InvalidCatalog)?)?;
                let mut sql = format!("FOREIGN KEY ({columns}) REFERENCES {parent}({target})");
                if c.confmatchtype == "f" {
                    sql.push_str(" MATCH FULL");
                }
                for (event, action) in [("UPDATE", &c.confupdtype), ("DELETE", &c.confdeltype)] {
                    let action = match action.as_str() {
                        "a" => continue, "r" => "RESTRICT", "c" => "CASCADE", "n" => "SET NULL", "d" => "SET DEFAULT",
                        _ => return Err(Error::InvalidCatalog),
                    };
                    sql.push_str(&format!(" ON {event} {action}"));
                }
                if c.condeferrable != 0 {
                    sql.push_str(" DEFERRABLE");
                    if c.condeferred != 0 {
                        sql.push_str(" INITIALLY DEFERRED");
                    }
                }
                if c.convalidated == 0 {
                    sql.push_str(" NOT VALID");
                }
                sql
            }
            "p" | "u" => {
                let kind = if c.contype == "p" {
                    "PRIMARY KEY"
                } else {
                    "UNIQUE"
                };
                let index = self.reader.require::<IndexEntry>(c.conindid)?;
                format!("{kind} ({})", self.index_keys(&index, false)?.join(", "))
            }
            "n" => {
                let attr = self.reader.required_column(&c)?;
                let inherit = if c.connoinherit != 0 { " NO INHERIT" } else { "" };
                let valid = if c.convalidated == 0 { " NOT VALID" } else { "" };
                format!("NOT NULL {}{inherit}{valid}", identifier(&attr.attname))
            }
            _ => return Err(Error::InvalidCatalog),
        };
        Ok(Some(definition))
    }
}

impl Resolver<'_, '_> {
    /// Report an internally owned column as its table. A leaf column is
    /// separately reportable unless an ancestor will be removed as a whole.
    pub fn type_dependents(self, oid: Oid) -> Result<Vec<String>> {
        use std::collections::BTreeSet;
        let r = self.reader;
        let mut tables = BTreeSet::new();
        let mut dependents = BTreeSet::new();
        let mut views = BTreeSet::new();
        for row in r.incoming(ObjectAddress::row_type(oid))? {
            let column = row.edge()?.dependent;
            if column.class_id == Rewrite::DEF.oid {
                let rule = r.require::<Rewrite>(column.object_id)?;
                if rule.ev_type == "1" {
                    views.insert(rule.ev_class);
                }
                continue;
            }
            if column.class_id != Class::DEF.oid || column.sub_id == 0 {
                continue;
            }
            let table = column.parent();
            if !tables.contains(&table) {
                for dep in r.outgoing(column)? {
                    let edge = dep.edge()?;
                    if edge.kind == DependencyKind::Internal && edge.referenced == table {
                        tables.insert(table);
                        break;
                    }
                }
            }
            dependents.insert(column);
        }
        let mut objects = Vec::new();
        for view in views {
            let name = self.relation_label(view)?.ok_or(Error::InvalidCatalog)?;
            objects.push(format!("view {name}"));
        }
        for column in dependents {
            let table = column.parent();
            let class = r.require::<Class>(table.object_id)?;
            if r.partition_parents(&class)?
                .iter()
                .any(|p| tables.contains(&ObjectAddress::relation(p.oid)))
            {
                continue;
            }
            let name = self
                .relation_label(class.oid)?
                .ok_or(Error::InvalidCatalog)?;
            if tables.contains(&table) {
                let label = format!("table {name}");
                if objects.last() != Some(&label) {
                    objects.push(label);
                }
            } else {
                let key = (i64::from(class.oid) << 16) | i64::from(column.sub_id);
                let attr = r.require::<Attribute>(key)?;
                objects.push(format!(
                    "column {} of table {name}",
                    identifier(&attr.attname)
                ));
            }
        }
        Ok(objects)
    }
}
