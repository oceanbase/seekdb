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

/// Resolved storage arbiters and parent key metadata for a partitioned
/// table's named unique, primary-key, or exclusion constraint.
pub struct PartitionConstraintArbiter {
    pub arbiters: Vec<storage_row::TabletId>,
    pub key_columns: Vec<u64>,
    pub immediate: bool,
    pub exclusion: bool,
    pub nulls_not_distinct: bool,
}

// PostgreSQL 19 pg_ts_dict.dat. Use the same catalog entries for input and output.
const BUILTIN_DICTIONARIES: &[(Oid, &str)] = &[(Oid(3765), "simple")];

// A clustered index or a logical TOAST relation shares storage with
// its owner. Its OID reserves a distinct address in the same allocation
// space as local tablet numbers, even though it owns no independent root.
fn mapped_node(class: &Class) -> Option<Oid> {
    (class.relfilenode.0 == 0 && matches!(class.relkind.as_str(), "i" | "t")).then_some(class.oid)
}

impl Trigger {
    pub(super) fn timing_label(&self) -> &'static str {
        if self.tgtype & 64 != 0 { "INSTEAD OF" } else if self.tgtype & 2 != 0 { "BEFORE" } else { "AFTER" }
    }

    pub(super) fn orientation_label(&self) -> &'static str {
        if self.tgtype & 1 != 0 { "ROW" } else { "STATEMENT" }
    }
}

impl Resolver<'_, '_> {
    /// Unqualified VACUUM and ANALYZE include tables outside search_path,
    /// but never a different backend's temporary schema.
    pub fn maintenance_tables(self, actor: Oid) -> Result<Vec<(String, String)>> {
        use sql_types::postgres::acl::Privileges;
        let mut tables = Vec::new();
        for class in self.reader.all::<Class>()? {
            if class.oid < Oid(FIRST) || class.relfilenode.0 == 0
                || class.relkind != "r" {
                continue;
            }
            let schema = self.reader.require::<Namespace>(class.relnamespace)?.nspname;
            if self.path.can_access(&schema)
                && self.reader.has_acl(&class, actor, Privileges::MAINTAIN, Default::default())? {
                tables.push((schema, class.relname));
            }
        }
        Ok(tables)
    }

    pub fn check_dependencies(self) -> Result<()> {
        self.reader.verify_dependencies()
    }

    /// Estimate groups for a simple column, including one group for NULLs.
    pub fn estimated_groups(self, relation: Oid, column: u64) -> Result<Option<f32>> {
        self.estimate_distinct(relation, column, true)
    }

    /// A strict join never matches a NULL key. Use only the estimated
    /// number of distinct non-null values when costing repeated lookups.
    pub fn estimated_join_keys(self, relation: Oid, column: u64) -> Result<Option<f32>> {
        self.estimate_distinct(relation, column, false)
    }

    fn estimate_distinct(self, relation: Oid, column: u64, count_null: bool) -> Result<Option<f32>> {
        let Some(attr) = self.reader.attributes(relation)?.into_iter()
            .find(|a| a._id as u64 == column && a.attisdropped == 0) else { return Ok(None) };
        let Some(stats) = self.reader.get::<Statistic>(attr._key)? else { return Ok(None) };
        let Some(rows) = self.estimated_rows(relation)? else { return Ok(None) };
        let distinct = stats.stadistinct.value();
        let groups = if distinct < 0.0 { -distinct * rows } else { distinct };
        let null_group = if count_null && stats.stanullfrac.value() > 0.0 { 1.0 } else { 0.0 };
        Ok(Some((groups + null_group).min(rows).round()))
    }

    /// Exact frequency estimates are usable for a low-cardinality join
    /// when the common-value list covers all non-null sample keys.
    pub fn integer_frequencies(self, relation: Oid, column: u64) -> Result<Vec<(i64, f32)>> {
        let Some(attr) = self.reader.attributes(relation)?.into_iter()
            .find(|a| a._id as u64 == column && a.attisdropped == 0) else { return Ok(vec![]) };
        let Some(stats) = self.reader.get::<Statistic>(attr._key)? else { return Ok(vec![]) };
        if stats.stakind1 != 1 { return Ok(vec![]) }
        let Some(keys) = stats.stavalues1.as_deref().and_then(|raw|
            sql_types::postgres::Array::parse(raw, Oid::INT8_ARRAY)) else { return Ok(vec![]) };
        let Some(freq) = stats.stanumbers1.as_deref().and_then(|raw|
            sql_types::postgres::Array::parse(raw, Oid::FLOAT4_ARRAY)) else { return Ok(vec![]) };
        let mut pairs = Vec::new();
        for (key, probability) in keys.elements.iter().zip(&freq.elements) {
            let Some(k) = key.as_ref().and_then(|s| s.parse().ok()) else { return Ok(vec![]) };
            let Some(p) = probability.as_ref().and_then(|s| s.parse::<f32>().ok()) else { return Ok(vec![]) };
            pairs.push((k,p));
        }
        if (pairs.iter().map(|(_,p)|p).sum::<f32>() + stats.stanullfrac.value() - 1.0).abs() > 0.0001 {
            pairs.clear();
        }
        Ok(pairs)
    }

    /// Selectivity of IS NOT NULL on an analyzed base column.
    pub fn nonnull_fraction(self, relation: Oid, column: u64) -> Result<Option<f32>> {
        let Some(attr) = self.reader.attributes(relation)?.into_iter()
            .find(|a| a._id as u64 == column && a.attisdropped == 0) else { return Ok(None) };
        Ok(self.reader.get::<Statistic>(attr._key)?.map(|s| 1.0 - s.stanullfrac.value()))
    }

    /// Estimated payload in bytes per heap row, excluding the row header.
    pub fn estimated_payload(self, relation: Oid) -> Result<i64> {
        let mut width = 0;
        for attr in self.reader.attributes(relation)? {
            if attr.attisdropped == 0 {
                if let Some(stats) = self.reader.get::<Statistic>(attr._key)? {
                    width += stats.stawidth;
                }
            }
        }
        Ok(width)
    }

    /// Split a signed index at distinct sample keys. The first and last
    /// ranges stay open so subsequent writes cannot escape the scan.
    pub fn integer_partitions(self, relation: Oid, column: u64, count: usize) -> Result<Vec<i64>> {
        let Some(attr) = self.reader.attributes(relation)?.into_iter()
            .find(|a| a._id as u64 == column && a.attisdropped == 0) else { return Ok(Vec::new()) };
        let Some(stats) = self.reader.get::<Statistic>(attr._key)? else { return Ok(Vec::new()) };
        if !matches!(stats.stakind1, 1 | 2) { return Ok(Vec::new()); }
        let Some(array) = stats.stavalues1.as_deref().and_then(|raw|
            sql_types::postgres::Array::parse(raw, Oid::INT8_ARRAY)) else { return Ok(Vec::new()) };
        let mut values = array.elements.iter().flatten().filter_map(|v|v.parse::<i64>().ok()).collect::<Vec<_>>();
        values.sort_unstable();
        values.dedup();
        if count == 0 || values.len() < count { return Ok(Vec::new()); }
        Ok((1..count).map(|i| values[i * values.len() / count - 1]).collect())
    }

    /// Estimate the fraction covered by a signed range using equal-population
    /// histogram bins. Without a histogram, or when common values have
    /// separate frequencies, leave the decision to the other access paths.
    pub fn integer_range_fraction(
        self, relation: Oid, column: u64, bound: i64, op: sql_types::postgres::Comparison,
    ) -> Result<Option<f64>> {
        use sql_types::postgres::{Array, Comparison};
        let Some(attr) = self.reader.attributes(relation)?.into_iter()
            .find(|a| a._id as u64 == column && a.attisdropped == 0) else { return Ok(None) };
        let Some(stats) = self.reader.get::<Statistic>(attr._key)? else { return Ok(None) };
        if stats.stakind1 != 2 { return Ok(None); }
        // Only use the average equality frequency for a histogram without
        // a separate list of common values. A hot key can dominate that list.
        if op == Comparison::Eq {
            return Ok(self.estimated_join_keys(relation, column)?.map(|groups|
                f64::from(1.0 - stats.stanullfrac.value()) / f64::from(groups.max(1.0))));
        }
        let Some(raw) = stats.stavalues1 else { return Ok(None) };
        let Some(bins) = Array::parse(&raw, Oid::INT8_ARRAY).and_then(|a| {
            a.elements.iter().map(|v| v.as_ref()?.parse::<i64>().ok()).collect::<Option<Vec<_>>>()
        }) else { return Ok(None) };
        if bins.len() < 2 { return Ok(None); }
        let inclusive = matches!(op, Comparison::Le | Comparison::Gt);
        let split = bins.partition_point(|n| *n < bound || (inclusive && *n == bound));
        let below = if split == 0 { 0.0 } else if split == bins.len() { 1.0 } else {
            let start = i128::from(bins[split - 1]);
            let span = i128::from(bins[split]) - start;
            let part = (i128::from(bound) - start + i128::from(inclusive)) as f64 / span as f64;
            (split as f64 - 1.0 + part) / (bins.len() - 1) as f64
        };
        let fraction = match op {
            Comparison::Le | Comparison::Lt => below,
            Comparison::Gt | Comparison::Ge => 1.0 - below,
            _ => return Ok(None),
        };
        Ok(Some(fraction * (1.0 - f64::from(stats.stanullfrac.value()))))
    }

    pub fn parallel_workers(self, relation: Oid) -> Result<Option<usize>> {
        let class = self.reader.require::<Class>(relation)?;
        Ok(class.reloptions.as_deref().and_then(|options|
            options.trim_matches(['{', '}']).split(',').find_map(|item|
                item.strip_prefix("parallel_workers=")?.parse().ok())))
    }

    pub fn estimated_rows(self, relation: Oid) -> Result<Option<f32>> {
        Ok(self.reader.get::<Class>(relation)?.map(|c| c.reltuples.value()).filter(|n| *n >= 0.0))
    }

    pub fn dictionary_oid(self, schema: Option<&str>, name: &str) -> Result<Option<Oid>> {
        if !self.builtin_namespace(schema)? { return Ok(None); }
        Ok(BUILTIN_DICTIONARIES.iter().find_map(|&(id, label)| (name == label).then_some(id)))
    }

    pub fn namespace_oid(self, name: &str) -> Result<Option<Oid>> {
        self.reader.namespace(name)
    }

    pub fn partition_tree(self, oid: Oid) -> Result<Vec<(Oid, Option<Oid>, bool, i64)>> {
        let Some(root) = self.reader.get::<Class>(oid)? else { return Ok(Vec::new()) };
        if root.relispartition == 0 && !matches!(root.relkind.as_str(), "p" | "I") {
            return Ok(Vec::new());
        }
        // Depth is relative to the requested subtree, parent identity is not.
        let parent = (root.relispartition != 0)
            .then(|| self.reader.partition_link(oid).map(|edge| edge.inhparent)).transpose()?;
        let mut queue = std::collections::VecDeque::from([(root, parent, 0)]);
        let mut rows = Vec::new();
        let mut seen = std::collections::HashSet::new();
        while let Some((class, parent, depth)) = queue.pop_front() {
            if !seen.insert(class.oid) { return Err(Error::InvalidCatalog); }
            let leaf = !matches!(class.relkind.as_str(), "p" | "I");
            rows.push((class.oid, parent, leaf, depth));
            if !leaf {
                for edge in self.reader.children::<Inheritance>(Oid(2187), class.oid)? {
                    if edge.inhdetachpending == 0 {
                        let child = self.reader.require::<Class>(edge.inhrelid)?;
                        queue.push_back((child, Some(class.oid), depth + 1));
                    }
                }
            }
        }
        Ok(rows)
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

    pub fn database_id_by_name(self, name: &str) -> Result<Option<Oid>> {
        Ok(self.reader.database_by_name(name)?.map(|db| db.oid))
    }

    pub fn operator_ids(self, schema: Option<&str>, symbol: &str) -> Result<Vec<Oid>> {
        let mut ids = Vec::new();
        for op in self.reader.all::<Operator>()? {
            if op.oprname == symbol && self.operator_oid(schema, symbol, op.oprleft, op.oprright)? == Some(op.oid) {
                ids.push(op.oid);
            }
        }
        Ok(ids)
    }

    pub fn object_name(self, kind: Oid, oid: Oid) -> Result<String> {
        if oid == Oid::INVALID && matches!(kind, Oid::REGOPER | Oid::REGOPERATOR) {
            return Ok("0".into());
        }
        if oid == Oid::INVALID { return Ok("-".into()); }
        match kind {
            Oid::REGPROC => self.procedure_label(oid),
            Oid::REGPROCEDURE => {
                let Some(p) = self.reader.get::<Proc>(oid)? else { return Ok(oid.to_string()) };
                let mut types = Vec::new();
                for arg in p.proargtypes.split_ascii_whitespace() {
                    let ty = Oid(arg.parse().map_err(|_| Error::InvalidCatalog)?);
                    types.push(self.format_type(ty, None)?);
                }
                Ok(format!("{}({})", self.function_label(oid)?, types.join(",")))
            }
            Oid::REGOPER => Ok(self.reader.get::<Operator>(oid)?
                .map_or_else(|| oid.to_string(), |op| op.oprname)),
            Oid::REGCOLLATION => Ok(self.reader.get::<Collation>(oid)?
                .map_or_else(|| oid.to_string(), |c| identifier(&c.collname))),
            Oid::REGDATABASE => Ok(self.reader.get::<Database>(oid)?
                .map_or_else(|| oid.to_string(), |d| identifier(&d.datname))),
            Oid::REGDICTIONARY => Ok(BUILTIN_DICTIONARIES.iter()
                .find_map(|&(id, name)| (id == oid).then(|| identifier(name)))
                .unwrap_or_else(|| oid.to_string())),
            Oid::REGOPERATOR => {
                if self.reader.get::<Operator>(oid)?.is_none() { return Ok(oid.to_string()) }
                Ok(self.operator_label(oid)?.trim_start_matches("operator ").to_owned())
            }
            Oid::REGTYPE => {
                if Oid::as_builtin(oid).is_none() && self.reader.get::<TypeDefinition>(oid)?.is_none() {
                    return Ok(oid.to_string());
                }
                self.format_type(oid, None)
            }
            Oid::REGROLE => Ok(self.reader.get::<Role>(oid)?
                .map_or_else(|| oid.to_string(), |r| identifier(&r.rolname))),
            Oid::REGNAMESPACE => Ok(self.reader.get::<Namespace>(oid)?
                .map_or_else(|| oid.to_string(), |n| identifier(&n.nspname))),
            Oid::REGCLASS => Ok(self.relation_label(oid)?.unwrap_or_else(|| oid.to_string())),
            _ => Err(Error::WrongObjectType),
        }
    }

    /// Bind all source names before checking privileges, then resolve the destination.
    pub fn reassign_role_ids(self, actor: Oid, names: &[&str], to: &str) -> Result<(Vec<Oid>, Oid)> {
        let ids = names.iter().map(|name| self.role_id(name)).collect::<Result<Vec<_>>>()?;
        for (&id, &name) in ids.iter().zip(names) {
            self.reader.check_owned_source(actor, id, name, "reassign")?;
        }
        let owner = self.role_id(to)?;
        if !self.reader.role_privilege(actor, owner, "SET")? {
            return Err(Error::CannotSetRole(to.into()));
        }
        Ok((ids, owner))
    }

    pub fn check_terminate_backend(self, target: Oid) -> Result<()> {
        let actor = self.current_role()?;
        if self.reader.superuser(actor)? { return Ok(()); }
        let detail = if self.reader.superuser(target)? {
            "Only roles with the SUPERUSER attribute may terminate processes of roles with the SUPERUSER attribute."
        } else if self.has_role_id(actor, target, "USAGE")? || self.has_role_id(actor, Oid(4200), "USAGE")? {
            return Ok(());
        } else {
            "Only roles with privileges of the role whose process is being terminated or with privileges of the \"pg_signal_backend\" role may terminate this process."
        };
        Err(Error::RolePermission("terminate process".into(), detail.into()))
    }

    pub fn role_identity(self, name: &str) -> Result<(Oid, bool)> {
        let role = self.reader.lookup::<Role>(Oid(2676), name.as_bytes())?.ok_or_else(|| Error::MissingMember("role", name.into()))?;
        Ok((role.oid, role.rolsuper != 0))
    }

    pub fn role_oid(self, name: &str) -> Result<Option<Oid>> {
        Ok(self.reader.lookup::<Role>(Oid(2676), name.as_bytes())?.map(|r| r.oid))
    }

    pub fn role_id(self, name: &str) -> Result<Oid> {
        self.reader.role_id(name)
    }

    pub fn execution_identity(self, oid: Oid) -> Result<(String, bool)> {
        let role = self.reader.require::<Role>(oid)?;
        Ok((role.rolname, role.rolsuper != 0))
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

    /// Namespaces alone do not determine visibility. Resolve the same name
    /// and signature in search-path order to account for shadowing.
    pub fn catalog_visible(self, class: Oid, oid: Oid) -> Result<Option<bool>> {
        macro_rules! row {
            ($record:ty) => {{
                let Some(row) = self.reader.get::<$record>(oid)? else { return Ok(None) };
                row
            }};
        }
        let first = match class {
            id if id == Operator::DEF.oid => {
                let op = row!(Operator);
                self.operator_oid(None, &op.oprname, op.oprleft, op.oprright)?
            }
            id if id == OperatorClass::DEF.oid => {
                let c = row!(OperatorClass);
                self.class_oid(c.opcmethod, TableName { schema: "", table: &c.opcname })?
            }
            id if id == OperatorFamily::DEF.oid => {
                let family = row!(OperatorFamily);
                self.find_in_path(None, |ns| {
                    let key = method_key(family.opfmethod, &family.opfname, ns);
                    Ok(self.reader.lookup::<OperatorFamily>(Oid(2754), &key)?.map(|r| r.oid))
                })?
            }
            id if id == Collation::DEF.oid => self.collation_oid(None, &row!(Collation).collname)?,
            id if id == Conversion::DEF.oid => self.named_object::<Conversion>(2669, &row!(Conversion).conname)?,
            id if id == Statistics::DEF.oid => self.named_object::<Statistics>(3997, &row!(Statistics).stxname)?,
            id if id == TextParser::DEF.oid => self.named_object::<TextParser>(3606, &row!(TextParser).prsname)?,
            id if id == TextConfig::DEF.oid => self.named_object::<TextConfig>(3608, &row!(TextConfig).cfgname)?,
            id if id == TextTemplate::DEF.oid => self.named_object::<TextTemplate>(3766, &row!(TextTemplate).tmplname)?,
            id if id == TextDictionary::DEF.oid => self.named_object::<TextDictionary>(3604, &row!(TextDictionary).dictname)?,
            _ => return Err(Error::WrongObjectType),
        };
        Ok(Some(first == Some(oid)))
    }

    fn named_object<T: Record<Key = Oid>>(self, index: u32, name: &str) -> Result<Option<Oid>> {
        self.find_in_path(None, |ns| {
            Ok(self.reader.lookup::<T>(Oid(index), &qualified(name, ns))?.map(|r| r.key()))
        })
    }

    pub fn function_visible(self, oid: Oid) -> Result<Option<bool>> {
        let Some(p) = self.reader.get::<Proc>(oid)? else { return Ok(None) };
        Ok(Some(self.visible_function(&p)?))
    }

    pub fn function_sql_body(self, oid: Oid) -> Result<Option<String>> {
        let Some(p) = self.reader.get::<Proc>(oid)? else { return Ok(None) };
        p.prosqlbody.is_some().then(|| self.render_sql_body(&p)).transpose()
    }

    fn render_sql_body(self, p: &Proc) -> Result<String> {
        let function = self.load_function(p.clone())?;
        Ok(match &function.body {
            query::FunctionBody::Expression(expr) => {
                let value = self.render_function_expression(expr, &p.argument_names()?, function.args.len())?;
                if function.atomic {
                    let target = match expr.as_ref() {
                        query::Expr::Case(_) => format!("\n         {value} AS \"case\""),
                        query::Expr::Call {
                            function: query::Function::ArrayConstructor,
                            ..
                        } => format!(" {value} AS \"array\""),
                        _ => format!(" {value}"),
                    };
                    format!("BEGIN ATOMIC\n SELECT{target};\nEND")
                } else {
                    format!("RETURN {value}")
                }
            }
            query::FunctionBody::SqlQuery {
                insert: Some(insert),
                ..
            } => {
                let sql = self.atomic_insert(
                    insert,
                    &function.args,
                    Some((&p.proname, &p.argument_names()?)),
                )?;
                format!("BEGIN ATOMIC\n{sql};\nEND")
            }
            query::FunctionBody::SqlQuery {
                select: Some(select),
                ..
            } => {
                let sql = self.atomic_select(select, &function.args, true)?;
                if function.atomic {
                    format!("BEGIN ATOMIC\n {sql};\nEND")
                } else {
                    let value = sql.strip_prefix("SELECT ").ok_or(Error::InvalidCatalog)?;
                    format!("RETURN {value}")
                }
            }
            query::FunctionBody::SqlQuery { updates, .. } if !updates.is_empty() => {
                format!("BEGIN ATOMIC\n{};\nEND", self.atomic_statement(updates)?)
            }
            query::FunctionBody::SqlQuery { .. }
                if function.atomic && p.prokind == ProcedureKind::Procedure =>
            {
                "BEGIN ATOMIC\nEND".into()
            }
            _ => return Err(Error::InvalidCatalog),
        })
    }

    pub fn function_sql(self, oid: Oid) -> Result<Option<String>> {
        let Some(p) = self.reader.get::<Proc>(oid)? else { return Ok(None) };
        let ns = self.reader.require::<Namespace>(p.pronamespace)?;
        let lang = self.reader.require::<Language>(p.prolang)?;
        let args = self.function_arguments(oid)?.ok_or(Error::InvalidCatalog)?;
        let (kind, result) = if p.prokind == ProcedureKind::Procedure {
            ("PROCEDURE", String::new())
        } else {
            let result = self.function_result(oid)?.ok_or(Error::InvalidCatalog)?;
            ("FUNCTION", format!("\n RETURNS {result}"))
        };
        let volatility = match p.provolatile {
            Volatility::Immutable => " IMMUTABLE",
            Volatility::Stable => " STABLE",
            Volatility::Volatile => "",
        };
        let parallel = match p.proparallel.as_str() {
            "s" => " PARALLEL SAFE",
            "r" => " PARALLEL RESTRICTED",
            _ => "",
        };
        let strict = if p.proisstrict != 0 { " STRICT" } else { "" };
        let options = if volatility.is_empty() && parallel.is_empty() && strict.is_empty() {
            String::new()
        } else {
            format!("\n{volatility}{parallel}{strict}")
        };
        let security = if p.prosecdef != 0 { "\n SECURITY DEFINER" } else { "" };
        let body = if p.prosqlbody.is_some() {
            self.render_sql_body(&p)?
        } else {
            let mut delimiter = format!("${}", kind.to_ascii_lowercase());
            while p.prosrc.contains(&delimiter) {
                delimiter.push('x');
            }
            delimiter.push('$');
            let library = p.probin.map_or_else(String::new, |library| {
                format!("'{}', ", library.replace('\'', "''"))
            });
            format!("AS {library}{delimiter}{}{delimiter}", p.prosrc)
        };
        Ok(Some(format!(
            "CREATE OR REPLACE {kind} {}.{}({args}){result}\n LANGUAGE {}{options}{security}\n{body}\n",
            identifier::quote(ns.nspname), identifier::quote(p.proname),
            identifier::quote(lang.lanname),
        )))
    }

    pub fn function_result(self, oid: Oid) -> Result<Option<String>> {
        let Some(p) = self.reader.get::<Proc>(oid)? else { return Ok(None) };
        if p.prokind == ProcedureKind::Procedure { return Ok(None); }
        let ty = self.format_type(p.prorettype, None)?;
        Ok(Some(if p.proretset != 0 { format!("SETOF {ty}") } else { ty }))
    }

    pub fn function_arguments(self, oid: Oid) -> Result<Option<String>> {
        self.describe_arguments(oid, true)
    }

    pub fn function_identity_arguments(self, oid: Oid) -> Result<Option<String>> {
        self.describe_arguments(oid, false)
    }

    fn describe_arguments(self, oid: Oid, include_defaults: bool) -> Result<Option<String>> {
        let Some(p) = self.reader.get::<Proc>(oid)? else { return Ok(None) };
        let names = p.argument_names()?;
        let fields = match sql_types::postgres::routines::routine(oid).map(|r| r.implementation) {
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
        if p.provariadic != Oid::INVALID {
            args.last_mut().ok_or(Error::InvalidCatalog)?.insert_str(0, "VARIADIC ");
        }
        if p.prokind == ProcedureKind::Aggregate {
            let agg = self.reader.require::<Aggregate>(oid)?;
            if agg.aggkind != AggregateKind::Normal {
                let direct = usize::try_from(agg.aggnumdirectargs).map_err(|_| Error::InvalidCatalog)?;
                if direct == args.len() && p.provariadic != Oid::INVALID {
                    // A merged variadic declaration appears on both sides.
                    args.push(args.last().ok_or(Error::InvalidCatalog)?.clone());
                }
                if direct >= args.len() { return Err(Error::InvalidCatalog); }
                let mut label = args[..direct].join(", ");
                if !label.is_empty() { label.push(' '); }
                label.push_str("ORDER BY ");
                label.push_str(&args[direct..].join(", "));
                return Ok(Some(label));
            }
        }
        if include_defaults {
            let (defaults, _) = self.parameter_defaults(&p)?;
            for (arg, value) in args.iter_mut().rev().zip(defaults.iter().rev()) {
                arg.push_str(" DEFAULT ");
                arg.push_str(&self.render_function_expression(value, &[], 0)?);
            }
        }
        if p.user_defined() {
            let procedure = p.prokind == ProcedureKind::Procedure;
            if let Some((modes, types)) = p.parameter_modes()? {
                let names = p
                    .proargnames
                    .as_deref()
                    .map(|data| {
                        sql_types::postgres::decode_text_array(data).ok_or(Error::InvalidCatalog)
                    })
                    .transpose()?
                    .unwrap_or_default();
                for (i, (mode, ty)) in modes.iter().zip(types).enumerate() {
                    match mode.as_str() {
                        "o" if i <= args.len() => {
                            let name = names
                                .get(i)
                                .filter(|s| !s.is_empty())
                                .map(|s| format!("{} ", identifier::quote(s.clone())))
                                .unwrap_or_default();
                            args.insert(i, format!("OUT {name}{}", self.format_type(ty, None)?));
                        }
                        "b" => args
                            .get_mut(i)
                            .ok_or(Error::InvalidCatalog)?
                            .insert_str(0, "INOUT "),
                        "i" if procedure => args
                            .get_mut(i)
                            .ok_or(Error::InvalidCatalog)?
                            .insert_str(0, "IN "),
                        "i" | "v" => {}
                        _ => return Err(Error::InvalidCatalog),
                    }
                }
            } else if procedure {
                for input in &mut args {
                    input.insert_str(0, "IN ");
                }
            }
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

    pub fn shared_description(self, object: Oid, class: &str) -> Result<Option<String>> {
        let Some(rel) = self.relation(TableName { schema: "pg_catalog", table: class })? else {
            return Ok(None);
        };
        let key = pair(object, i64::from(rel.oid()));
        Ok(self.reader.lookup::<SharedDescription>(Oid(2397), &key)?.map(|d| d.description))
    }

    pub fn tablespace_location(self, oid: Oid) -> Result<Option<String>> {
        Ok(self.reader.get::<Tablespace>(oid)?.map(|_| String::new()))
    }

    fn stored_bytes(self, shared: bool) -> Result<u64> {
        let mut bytes = 0;
        for c in self.reader.all::<Class>()? {
            if (c.relisshared != 0) == shared && c.relfilenode.0 != 0 {
                let db = if shared { GLOBAL } else { self.reader.db };
                bytes += self.reader.snapshot.sstable_bytes(c.root(db)?)?;
            }
        }
        Ok(bytes)
    }

    pub fn database_size(self, name: &str) -> Result<u64> {
        self.reader.database(name)?.resolver().stored_bytes(false)
    }

    pub fn database_size_by_oid(self, oid: Oid) -> Result<Option<u64>> {
        self.reader.get::<Database>(oid)?.map(|db| self.database_size(&db.datname)).transpose()
    }

    pub fn tablespace_size_by_name(self, name: &str) -> Result<Option<u64>> {
        let space = self.reader.lookup::<Tablespace>(Oid(2698), name.as_bytes())?
            .ok_or_else(|| Error::MissingMember("tablespace", name.into()))?;
        self.tablespace_size(space.oid)
    }

    pub fn tablespace_size(self, oid: Oid) -> Result<Option<u64>> {
        if self.reader.get::<Tablespace>(oid)?.is_none() { return Ok(None) }
        if oid == Oid(1664) { return self.stored_bytes(true).map(Some); }
        let mut bytes = 0;
        for db in self.reader.all::<Database>()? {
            if db.dattablespace == oid {
                bytes += self.database_size(&db.datname)?;
            }
        }
        Ok(Some(bytes))
    }

    pub fn has_role(self, user: &str, role: &str, privilege: &str) -> Result<bool> {
        self.reader.role_privilege(self.role_id(user)?, self.role_id(role)?, privilege)
    }

    pub fn has_role_id(self, actor: Oid, target: Oid, privilege: &str) -> Result<bool> {
        self.reader.role_privilege(actor, target, privilege)
    }

    pub fn acl_object(self, kind: AclKind, name: &str) -> Result<Oid> {
        self.reader.acl_object(kind, name)
    }

    pub fn require_database(self, actor: Oid, mode: sql_types::postgres::acl::Privileges) -> Result<()> {
        self.reader.require_database(actor, mode)
    }

    pub fn table_size(self, oid: Oid) -> Result<Option<u64>> {
        let Some(class) = self.reader.get::<Class>(oid)? else { return Ok(None) };
        // External values live in the owning row version. The auxiliary
        // catalog entry has no separately allocated storage.
        if class.relkind == "t" { return Ok(Some(0)); }
        if class.relfilenode.0 == 0 { return Ok(Some(0)); }
        let db = if class.relisshared != 0 { GLOBAL } else { self.reader.db };
        Ok(Some(self.reader.snapshot.sstable_bytes(class.root(db)?)?))
    }

    pub fn type_visible(self, oid: Oid) -> Result<Option<bool>> {
        let Some(ty) = self.reader.get::<TypeDefinition>(oid)? else {
            return Ok(None);
        };
        Ok(Some(self.type_oid(None, &ty.typname)? == Some(oid)))
    }

    pub fn format_type(self, oid: Oid, typmod: Option<i32>) -> Result<String> {
        if let Some(ty) = Oid::as_builtin(oid) {
            let m = typmod.unwrap_or(-1);
            if m >= 0 && ty.is_true_array() {
                if let Some(element) = ty.array_element() {
                    return Ok(format!("{}[]", self.format_type(element, typmod)?));
                }
            }
            return Ok(match ty {
                Oid::BIT if typmod == Some(-1) => "\"bit\"".into(),
                Oid::BIT | Oid::VARBIT if m >= 1 => format!("{}({m})", oid.display_name()),
                Oid::BPCHAR if typmod == Some(-1) => "bpchar".into(),
                Oid::VARCHAR | Oid::BPCHAR if m >= 4 => {
                    format!("{}({})", ty.display_name(), m - 4)
                }
                Oid::NUMERIC if m >= 4 => {
                    let precision = (m - 4) >> 16;
                    let scale = (((m - 4) & 2047) ^ 1024) - 1024;
                    format!("numeric({precision},{scale})")
                }
                Oid::TIME if m >= 0 => format!("time({m}) without time zone"),
                Oid::INTERVAL if m >= 0 => sql_types::postgres::interval::Range::declaration(m).ok_or(Error::InvalidCatalog)?,
                Oid::TIME_WITH_TIME_ZONE if m >= 0 => format!("time({m}) with time zone"),
                Oid::TIMESTAMP if m >= 0 => format!("timestamp({m}) without time zone"),
                Oid::TIMESTAMPTZ if m >= 0 => format!("timestamp({m}) with time zone"),
                _ => ty.display_name().into(),
            });
        }
        let Some(ty) = self.reader.get::<TypeDefinition>(oid)? else {
            return Ok("???".into());
        };
        if ty.typelem != Oid::INVALID {
            let element = self.reader.require::<TypeDefinition>(ty.typelem)?;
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
    pub fn expression_definition(self, node: &str, relation: Oid, pretty: bool) -> Result<Option<String>> {
        if node.is_empty() {
            return Ok(None);
        }
        if relation != Oid::INVALID {
            let Some(class) = self.reader.get::<Class>(relation)? else { return Ok(None) };
            if class.relpartbound.as_deref() == Some(node) {
                return self.partition_bound(&class).map(Some);
            }
        }
        if let Ok((defaults, _)) = query::codec::decode_argument_defaults(node.as_bytes(), &self) {
            let values = defaults.iter().map(|expr| self.render_function_expression(expr, &[], 0))
                .collect::<Result<Vec<_>>>()?;
            return Ok(Some(values.join(", ")));
        }
        if let Ok(expr) = query::codec::decode_default(node.as_bytes(), &self) {
            return self.render_expression(relation, &expr, pretty).map(Some);
        }
        let (values, _) = query::codec::decode_expressions(relation, node.as_bytes(), &self)
            .map_err(|_| Error::InvalidCatalog)?;
        let expressions = values.iter().map(|expr| self.render_expression(relation, expr, pretty))
            .collect::<Result<Vec<_>>>()?;
        Ok(Some(expressions.join(", ")))
    }

    pub fn statistics_oid(self, name: TableName<'_>) -> Result<Option<Oid>> {
        self.find_in_path((!name.schema.is_empty()).then_some(name.schema), |ns| {
            Ok(self.reader.lookup::<Statistics>(Oid(3997), &qualified(name.table, ns))?.map(|s| s.oid))
        })
    }

    pub fn statistics_expressions(self, oid: Oid) -> Result<Option<Vec<String>>> {
        let Some(stats) = self.reader.get::<Statistics>(oid)? else { return Ok(None) };
        if stats.stxexprs.is_none() { return Ok(None); }
        let (exprs, _) = stats.expressions(self.reader)?;
        Ok(Some(exprs.iter().map(|expr| self.render_expression(stats.stxrelid, expr, false))
            .collect::<Result<Vec<_>>>()?))
    }

    fn statistics_items(self, stats: &Statistics) -> Result<String> {
        let mut items = self.key_names(stats.stxrelid, &stats.stxkeys)?;
        let (exprs, _) = stats.expressions(self.reader)?;
        for expr in &exprs {
            let text = self.render_expression(stats.stxrelid, expr, false)?;
            let function = matches!(expr, query::Expr::Call {
                function: query::Function::Procedure(proc), ..
            } if proc.operator.is_none());
            items.push(if function || (text.starts_with('(') && text.ends_with(')')) {
                text
            } else { format!("({text})") });
        }
        Ok(items.join(", "))
    }

    pub fn statistics_columns(self, oid: Oid) -> Result<Option<String>> {
        self.reader.get::<Statistics>(oid)?.map(|stats| self.statistics_items(&stats)).transpose()
    }

    pub fn statistics_definition(self, oid: Oid) -> Result<Option<String>> {
        let Some(stats) = self.reader.get::<Statistics>(oid)? else { return Ok(None) };
        let schema = self.reader.require::<Namespace>(stats.stxnamespace)?;
        let table = self.relation_label(stats.stxrelid)?.ok_or(Error::InvalidCatalog)?;
        let kinds = stats.kinds();
        let options = if kinds.is_empty() || kinds.len() == 3 { String::new() }
            else { format!(" ({})", kinds.join(", ")) };
        Ok(Some(format!("CREATE STATISTICS {}.{}{options} ON {} FROM {table}",
            identifier(&schema.nspname), identifier(&stats.stxname), self.statistics_items(&stats)?)))
    }

    pub(super) fn render_expression(self, owner: Oid, expr: &query::Expr, pretty: bool) -> Result<String> {
        let text = self.render_row(owner, std::slice::from_ref(expr), pretty)?
            .pop().ok_or(Error::InvalidCatalog)?;
        Self::format_expression(expr, text, pretty)
    }

    pub(super) fn format_expression(expr: &query::Expr, text: String, pretty: bool) -> Result<String> {
        let operator = matches!(expr, query::Expr::Call {
            function: query::Function::Procedure(proc), ..
        } if proc.operator.is_some());
        if pretty && (operator || matches!(expr, query::Expr::Predicate(_))) {
            if let Some(body) = text.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
                return Ok(body.to_owned());
            }
        }
        Ok(text)
    }

    pub(crate) fn index_expression_label(self, owner: Oid, expr: &query::Expr, pretty: bool) -> Result<String> {
        let sql = self.render_expression(owner, expr, pretty)?;
        Ok(match expr {
            query::Expr::Call { function: query::Function::Sql { .. }, .. } => sql,
            query::Expr::Call { function: query::Function::Procedure(p), .. } if p.operator.is_none() => sql,
            _ => format!("({sql})"),
        })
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
                self.index_expression_label(index.indrelid, expr, pretty)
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
                Ok(identifier::quote(column.attname.clone()))
            })
            .collect()
    }

    fn collect_partition_arbiters(
        self,
        table: &crate::Relation,
        index: Oid,
        targets: &mut Vec<storage_row::TabletId>,
    ) -> Result<()> {
        let children = self.partition_tree(index)?.into_iter()
            .filter_map(|(id, _, leaf, _)| leaf.then_some(id))
            .collect::<std::collections::BTreeSet<_>>();
        for leaf in table.leaves() {
            // The leaf reports duplicate primary keys on its base tablet.
            // The parent index tree carries catalog OIDs for both kinds.
            if leaf.primary_index_oid().is_some_and(|id| children.contains(&id)) {
                targets.push(leaf.leaf()?.base.tablet);
                continue;
            }
            let child = leaf.indexes().iter().find(|i| children.contains(&i.oid))
                .ok_or(Error::InvalidCatalog)?;
            targets.push(leaf.index_target(child.oid)?.tablet);
        }
        Ok(())
    }

    /// Resolve a named constraint on a partitioned table to its leaf arbiter
    /// tablets and parent key column IDs using the current catalog snapshot.
    pub fn partition_constraint_arbiter(
        self,
        table: &crate::Relation,
        name: &[u8],
    ) -> Result<PartitionConstraintArbiter> {
        let oid = self.unique_constraint_index(table.oid(), name)?;
        let index = self.reader.require::<IndexEntry>(oid)?;
        let exclusion = index.indisexclusion != 0;
        let nulls_not_distinct = index.indnullsnotdistinct != 0;
        if index.indimmediate == 0 {
            return Ok(PartitionConstraintArbiter {
                arbiters: Vec::new(),
                key_columns: Vec::new(),
                immediate: false,
                exclusion,
                nulls_not_distinct,
            });
        }
        if index.indisvalid == 0 || (!exclusion && (index.indisunique == 0 || index.indpred.is_some())) {
            return Err(Error::UnsupportedConstraint);
        }
        let mut arbiters = Vec::new();
        self.collect_partition_arbiters(table, oid, &mut arbiters)?;
        let key_columns = if exclusion {
            Vec::new()
        } else {
            index.indkey.split_ascii_whitespace()
                .take(usize::try_from(index.indnkeyatts)?)
                .map(|key| {
                    let n = key.parse::<u16>().map_err(|_| Error::InvalidCatalog)?;
                    if n == 0 {
                        return Err(Error::UnsupportedConstraint);
                    }
                    let attr = self.reader.require::<Attribute>((i64::from(index.indrelid) << 16) | i64::from(n))?;
                    Ok(u64::try_from(attr._id)?)
                })
                .collect::<Result<Vec<_>>>()?
        };
        Ok(PartitionConstraintArbiter {
            arbiters,
            key_columns,
            immediate: true,
            exclusion,
            nulls_not_distinct,
        })
    }

    /// Infer uniqueness on the named relation, then map only attached
    /// descendants of the matching indexes to storage-level arbiters.
    pub fn partition_arbiters(
        self, table: &crate::Relation, fields: &[u64], options: &[(crate::InferenceKey, crate::ColumnKey)],
    ) -> Result<(Vec<storage_row::TabletId>, bool, bool)> {
        let mut targets = Vec::new();
        let mut nulls_not_distinct = false;
        let mut matched = false;
        for index in self.reader.children::<IndexEntry>(Oid(2678), table.oid())? {
            if index.indisunique == 0 || index.indisvalid == 0 || index.indimmediate == 0
                || index.indpred.is_some() || !self.infer_index(table, index.indexrelid, fields, &[], options)? {
                continue;
            }
            matched = true;
            nulls_not_distinct |= index.indnullsnotdistinct != 0;
            self.collect_partition_arbiters(table, index.indexrelid, &mut targets)?;
        }
        Ok((targets, nulls_not_distinct, matched))
    }

    /// Base columns of candidate join indexes in planner traversal order.
    /// Predicate implication runs before parameterized paths are considered.
    pub fn join_index_columns(self, table: Oid) -> Result<(bool, Vec<Vec<u64>>)> {
        let mut indexes = self.reader.index_entries(table)?;
        indexes.sort_by_key(|i| std::cmp::Reverse(i.indexrelid));
        let mut partial = false;
        let mut columns = Vec::new();
        for index in indexes.iter().filter(|i| i.indisvalid != 0) {
            partial |= index.indpred.is_some();
            let keys = index.indkey.split_whitespace().take(usize::try_from(index.indnkeyatts)?)
                .filter_map(|s| s.parse::<u16>().ok().filter(|n| *n > 0))
                .map(|n| -> Result<u64> {
                    let field = self.reader.require::<Attribute>((i64::from(table) << 16) | i64::from(n))?;
                    Ok(u64::try_from(field._id)?)
                })
                .collect::<Result<Vec<_>>>()?;
            if !keys.is_empty() { columns.push(keys); }
        }
        Ok((partial, columns))
    }

    /// Return a smallest immediate unique key among the grouping columns.
    /// Equality must agree with GROUP BY and nulls must identify one row.
    pub fn grouping_key(
        self, table: Oid, only: bool, available: &[u64],
    ) -> Result<Option<Vec<u64>>> {
        self.unique_key(table, only, available, true)
    }

    /// A strict equality never matches a NULL key. Multiple NULLs in a
    /// unique index therefore cannot multiply the outer tuple.
    pub fn strict_join_key(self, table: Oid, only: bool, available: &[u64]) -> Result<bool> {
        Ok(self.unique_key(table, only, available, false)?.is_some())
    }

    /// Match the complete referencing-to-referenced column mapping.
    /// A partial set of equalities cannot use referential selectivity.
    pub fn foreign_join(self, child: Oid, parent: Oid, pairs: &[(u64, u64)]) -> Result<bool> {
        for c in self.reader.constraints(child)? {
            if c.contype != "f" || c.confrelid != parent || c.convalidated == 0
                || c.conenforced == 0 || c.condeferrable != 0 {
                continue;
            }
            let key = self.reader.foreign_key(&c)?;
            if key.columns.len() == pairs.len() && key.casts.is_empty()
                && key.columns.into_iter().zip(key.referenced).all(|p| pairs.contains(&p)) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// A parent's local constraints need not hold for inherited rows.
    /// NOT VALID sets attnotnull before existing rows have been checked.
    pub fn read_required_attributes(self, table: Oid, only: bool) -> Result<Vec<u64>> {
        let Some(class) = self.reader.get::<Class>(table)? else { return Ok(Vec::new()) };
        if class.relkind != "r" || (!only && class.relhassubclass != 0)
            || self.reader.constraints(table)?.iter().any(|c|
                c.contype == "n" && (c.convalidated == 0 || c.conenforced == 0))
        {
            return Ok(Vec::new());
        }
        self.required_attributes(table)
    }

    /// Read the base constraint after an outer join that previously
    /// made its output nullable has been reduced.
    pub fn required_attributes(self, table: Oid) -> Result<Vec<u64>> {
        self.reader.attributes(table)?.iter()
            .filter(|a| a.attnum > 0 && a.attisdropped == 0 && a.attnotnull != 0)
            .map(|a| Ok(u64::try_from(a._id)?)).collect()
    }

    pub fn has_row_security(self, table: Oid) -> Result<bool> {
        Ok(self.reader.get::<Class>(table)?.is_some_and(|class| class.relrowsecurity != 0))
    }

    /// A correlated input can be probed once instead of per outer tuple
    /// only when each read has the same policy-independent visibility.
    pub fn repeatable_scan(self, table: Oid, only: bool) -> Result<bool> {
        Ok(self.reader.get::<Class>(table)?.is_some_and(|class|
            class.relkind == "r" && class.relrowsecurity == 0
                && (only || class.relhassubclass == 0)))
    }

    /// Row security can make the visible set differ between scans even
    /// for identical relation IDs. Never merge such scans.
    pub fn self_join_key(
        self, table: Oid, only: bool, columns: &[u64], expressions: &[query::Expr],
    ) -> Result<bool> {
        let Some(class) = self.reader.get::<Class>(table)? else { return Ok(false) };
        if class.relrowsecurity != 0 || class.relkind != "r" { return Ok(false); }
        if !columns.is_empty() && self.strict_join_key(table, only, columns)? { return Ok(true); }
        if expressions.is_empty() || (!only && class.relhassubclass != 0
            && !self.reader.children::<Inheritance>(Oid(2187), table)?.is_empty())
        {
            return Ok(false);
        }
        // Expression identity includes the resolved operator, operands and
        // result type. Only default comparison semantics imply row identity.
        for index in self.reader.index_entries(table)? {
            if index.indnkeyatts != 1 || index.indisunique == 0 || index.indisvalid == 0
                || index.indimmediate == 0 || index.indpred.is_some() || index.indexprs.is_none()
            {
                continue;
            }
            for expr in expressions {
                if self.single_index_key_matches(index.indexrelid, expr)? { return Ok(true); }
            }
        }
        Ok(false)
    }

    fn unique_key(
        self, table: Oid, only: bool, available: &[u64], nulls_match: bool,
    ) -> Result<Option<Vec<u64>>> {
        let Some(class) = self.reader.get::<Class>(table)? else { return Ok(None) };
        if !matches!(class.relkind.as_str(), "r" | "p")
            || (!only && class.relkind == "r" && class.relhassubclass != 0
                && !self.reader.children::<Inheritance>(Oid(2187), table)?.is_empty())
        {
            return Ok(None);
        }
        let mut best: Option<Vec<u64>> = None;
        'index: for index in self.reader.index_entries(table)? {
            let count = usize::try_from(index.indnkeyatts)?;
            if count == 0 || count > available.len() || best.as_ref().is_some_and(|key| count >= key.len())
                || index.indisunique == 0 || index.indisvalid == 0 || index.indimmediate == 0
                || index.indpred.is_some() || index.indexprs.is_some()
            {
                continue;
            }
            let mut key = Vec::with_capacity(count);
            let parts = index.indkey.split_whitespace().zip(index.indclass.split_whitespace())
                .zip(index.indcollation.split_whitespace());
            for ((attr, op), collation) in parts.take(count) {
                let Ok(number) = attr.parse::<u16>() else { continue 'index };
                if number == 0 { continue 'index; }
                let field = self.reader.require::<Attribute>((i64::from(table) << 16) | i64::from(number))?;
                let id = u64::try_from(field._id)?;
                if !available.contains(&id) || field.attisdropped != 0
                    || (nulls_match && field.attnotnull == 0 && index.indnullsnotdistinct == 0)
                    || collation.parse::<u32>().ok() != Some(field.attcollation.0)
                {
                    continue 'index;
                }
                let op = Oid(op.parse().map_err(|_| Error::InvalidCatalog)?);
                if self.reader.require::<OperatorClass>(op)?.opcdefault == 0 { continue 'index; }
                key.push(id);
            }
            if key.len() == count {
                best = Some(key);
            }
        }
        Ok(best)
    }

    /// A single expression under the default operator class and collation.
    pub fn single_index_expression(self, oid: Oid) -> Result<Option<query::Expr>> {
        let index = self.reader.require::<IndexEntry>(oid)?;
        let mut parts = self.reader.index_parts(&index)?.parts;
        if parts.len() != 1 { return Ok(None); }
        Ok(match parts.pop() {
            Some(crate::IndexPart::Expression(expr, options)) if options == Default::default() => Some(expr.value),
            _ => None,
        })
    }

    pub fn single_index_key_matches(self, oid: Oid, value: &query::Expr) -> Result<bool> {
        use crate::IndexPart;
        let index = self.reader.require::<IndexEntry>(oid)?;
        let parts = self.reader.index_parts(&index)?.parts;
        Ok(match parts.as_slice() {
            [IndexPart::Expression(expr, options)] => *options == Default::default() && &expr.value == value,
            [IndexPart::Column(id, order)] => *order == Default::default()
                && matches!(value, query::Expr::Column(query::ColumnRef::Column(var))
                    if var.catalog_id() == Some(query::CatalogColumnId(*id))),
            _ => false,
        })
    }

    /// Normalize both sides of inference without changing the stored index
    /// definition. COALESCE cannot reach its fallback after a proven NOT NULL
    /// column of the same type. Keep the original per-key catalog options.
    pub fn infer_index(
        self, table: &crate::Relation, oid: Oid, fields: &[u64], expressions: &[query::Expr],
        required: &[(crate::InferenceKey, crate::ColumnKey)],
    ) -> Result<bool> {
        use crate::{IndexPart, InferenceKey};
        use query::{ColumnRef, Expr};
        #[derive(PartialEq)]
        enum Key<'a> { Column(u64), Expression(&'a Expr) }
        fn normalize<'a>(table: &crate::Relation, expr: &'a Expr) -> Key<'a> {
            if let Expr::Coalesce { operands, return_type, .. } = expr {
                if let Some(Expr::Column(ColumnRef::Column(var))) = operands.first() {
                    if let Some(id) = var.catalog_id() {
                        if table.codec().columns().iter().any(|c| c.id == id.0
                            && c.not_null_for_read && &c.column_type.sql_type == return_type)
                        {
                            return Key::Column(id.0);
                        }
                    }
                }
            }
            Key::Expression(expr)
        }
        let index = self.reader.require::<IndexEntry>(oid)?;
        let parts = if index.is_tuple() {
            self.reader.index_parts(&index)?.parts
        } else {
            // Compact unique indexes store only the attribute numbers.
            index.indkey.split_ascii_whitespace().take(usize::try_from(index.indnkeyatts)?)
                .map(|key| {
                    let n = key.parse::<u16>().map_err(|_| Error::InvalidCatalog)?;
                    let attr = self.reader.require::<Attribute>((i64::from(index.indrelid) << 16) | i64::from(n))?;
                    Ok(IndexPart::Column(attr._id.try_into()?, Default::default()))
                }).collect::<Result<Vec<_>>>()?
        };
        let actual = parts.iter().filter_map(|part| match part {
            IndexPart::Column(id, _) => Some(Key::Column(*id)),
            IndexPart::Expression(expr, _) => Some(normalize(table, &expr.value)),
            IndexPart::Included(_) => None,
        }).collect::<Vec<_>>();
        let requested = fields.iter().copied().map(Key::Column)
            .chain(expressions.iter().map(|expr| normalize(table, expr))).collect::<Vec<_>>();
        if actual.iter().any(|key| !requested.contains(key))
            || requested.iter().any(|key| !actual.contains(key)) {
            return Ok(false);
        }
        for (key, options) in required {
            let key = match key {
                InferenceKey::Column(id) => Key::Column(*id),
                InferenceKey::Expression(expr) => normalize(table, expr),
            };
            let mut found = false;
            for ((part, collation), class) in actual.iter().zip(index.indcollation.split_whitespace())
                .zip(index.indclass.split_whitespace()) {
                if *part != key { continue; }
                let parse = |value: &str| value.parse().map(Oid).map_err(|_| Error::InvalidCatalog);
                if let Some(oid) = options.collation {
                    if oid != parse(collation)? { continue; }
                }
                if let Some(oid) = options.opclass {
                    let expected = self.reader.require::<OperatorClass>(oid)?;
                    let actual = self.reader.require::<OperatorClass>(parse(class)?)?;
                    if actual.opcfamily != expected.opcfamily || actual.opcintype != expected.opcintype {
                        continue;
                    }
                }
                found = true;
                break;
            }
            if !found { return Ok(false); }
        }
        Ok(true)
    }

    /// ON CONFLICT infers an index by the set of key attributes and bound
    /// expressions. Sort directions, repetitions and included columns do not
    /// identify a different set of uniqueness keys.
    pub fn index_keys_match(self, oid: Oid, fields: &[u64], expressions: &[query::Expr]) -> Result<bool> {
        use crate::IndexPart;
        let index = self.reader.require::<IndexEntry>(oid)?;
        let parts = self.reader.index_parts(&index)?.parts;
        for part in &parts {
            match part {
                IndexPart::Column(id, _) if !fields.contains(id) => return Ok(false),
                IndexPart::Expression(expr, _) if !expressions.contains(&expr.value) => return Ok(false),
                _ => {}
            }
        }
        Ok(fields.iter().all(|field| parts.iter().any(|part|
            matches!(part, IndexPart::Column(id, _) if id == field)))
            && expressions.iter().all(|expr| parts.iter().any(|part|
                matches!(part, IndexPart::Expression(value, _) if &value.value == expr))))
    }

    pub(crate) fn opclass_label(self, op: &OperatorClass) -> Result<String> {
        let name = identifier(&op.opcname);
        if self.catalog_visible(OperatorClass::DEF.oid, op.oid)? == Some(true) {
            return Ok(name);
        }
        let schema = self.reader.require::<Namespace>(op.opcnamespace)?;
        Ok(format!("{}.{name}", identifier(&schema.nspname)))
    }

    pub fn index_predicate(self, oid: Oid) -> Result<Option<query::Expr>> {
        let index = self.reader.require::<IndexEntry>(oid)?;
        index.indpred.as_deref().map(|data| self.generation_expression(index.indrelid, data.as_bytes())).transpose()
    }


    pub fn index_definition(self, oid: Oid, column: i64, pretty: bool) -> Result<Option<String>> {
        let Some(index) = self.reader.get::<IndexEntry>(oid)? else {
            return Ok(None);
        };
        let mut keys = self.index_keys(&index, pretty)?;
        if column != 0 {
            let key = usize::try_from(column)
                .ok()
                .and_then(|n| n.checked_sub(1))
                .and_then(|n| keys.get(n));
            return Ok(Some(key.cloned().unwrap_or_default()));
        }
        let class = self.reader.require::<Class>(oid)?;
        for (key, part) in keys.iter_mut().zip(self.reader.index_parts(&index)?.parts) {
            if let Some(options) = part.options() {
                if let Some(oid) = options.collation {
                    key.push_str(" COLLATE ");
                    key.push_str(&identifier(&self.collation_name(oid)?));
                }
                // GIN uses its single catalog class below for both column
                // and expression keys, including extension operator classes.
                if let Some(oid) = options.opclass.filter(|_| class.relam != crate::opclass::GIN) {
                    key.push(' ');
                    key.push_str(&self.opclass_label(&self.reader.require::<OperatorClass>(oid)?)?);
                }
            }
        }
        for (key, order) in keys.iter_mut().zip(index.key_orders()?) {
            if order.descending {
                key.push_str(" DESC");
            }
            if order.nulls_first != order.descending {
                key.push_str(if order.nulls_first { " NULLS FIRST" } else { " NULLS LAST" });
            }
        }
        let base = self.reader.require::<Class>(index.indrelid)?;
        let ns = self.reader.require::<Namespace>(base.relnamespace)?;
        let method = self.reader.require::<AccessMethod>(class.relam)?;
        if class.relam == crate::opclass::GIN {
            let op = self.reader.require::<OperatorClass>(index.single_class()?)?;
            let key = keys.first_mut().ok_or(Error::InvalidCatalog)?;
            if op.opcdefault == 0 {
                key.push(' ');
                key.push_str(&self.opclass_label(&op)?);
            }
        }
        let nulls = if index.indnullsnotdistinct != 0 { " NULLS NOT DISTINCT" } else { "" };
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
            format!("{}.{}", identifier::quote(ns.nspname), identifier::quote(base.relname))
        };
        let only = if base.relkind == "p" { "ONLY " } else { "" };
        let (keys, included) = keys.split_at_checked(index.indnkeyatts.try_into()?).ok_or(Error::InvalidCatalog)?;
        let include = if included.is_empty() { String::new() } else { format!(" INCLUDE ({})", included.join(", ")) };
        Ok(Some(format!(
            "CREATE {unique}INDEX {} ON {only}{table} USING {} ({}){include}{nulls}{predicate}",
            identifier::quote(class.relname),
            identifier(&method.amname),
            keys.join(", ")
        )))
    }

    pub(super) fn trigger_action(self, t: &Trigger) -> Result<String> {
        let args = std::str::from_utf8(&t.tgargs).map_err(|_| Error::InvalidCatalog)?
            .split_terminator('\0').map(|s| format!("'{}'", s.replace('\'', "''")))
            .collect::<Vec<_>>().join(", ");
        Ok(format!("EXECUTE FUNCTION {}({args})", self.function_label(t.tgfoid)?))
    }

    pub(super) fn trigger_condition_sql(self, t: &Trigger, pretty: bool) -> Result<Option<String>> {
        t.qualification(self.reader)?.map(|(expr, _)| self.render_trigger(t.tgrelid, &expr, pretty)).transpose()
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
        let condition = self.trigger_condition_sql(&t, pretty)?;
        let action = self.trigger_action(&t)?;
        let constraint = t.tgconstraint != Oid::INVALID;
        let kind = if constraint { "CONSTRAINT " } else { "" };
        let timing = t.timing_label();
        let each = t.orientation_label();
        let attrs = t.update_attributes(self.reader)?;
        let update = if attrs.is_empty() { "UPDATE".to_string() } else {
            format!("UPDATE OF {}", attrs.into_iter().map(|a| quote(a.attname)).collect::<Vec<_>>().join(", "))
        };
        let event = [(4, "INSERT"), (8, "DELETE"), (16, update.as_str()), (32, "TRUNCATE")].into_iter()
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
        if t.tgoldtable.is_some() || t.tgnewtable.is_some() {
            sql.push_str(" REFERENCING");
            if let Some(alias) = t.tgoldtable {
                sql.push_str(&format!(" OLD TABLE AS {}", quote(alias)));
            }
            if let Some(alias) = t.tgnewtable {
                sql.push_str(&format!(" NEW TABLE AS {}", quote(alias)));
            }
        }
        sql.push_str(&format!(" FOR EACH {each}"));
        if let Some(condition) = condition {
            sql.push_str(&format!(" WHEN ({condition})"));
        }
        sql.push(' ');
        sql.push_str(&action);
        Ok(Some(sql))
    }

    pub fn describe_object(self, class: Oid, oid: Oid, sub: i64) -> Result<Option<String>> {
        use sql_types::postgres::identifier::quote;
        if oid == Oid::INVALID { return Ok(None); }
        Ok(Some(match class {
            Oid(2618) => {
                let Some(rule) = self.reader.get::<Rewrite>(oid)? else { return Ok(None) };
                let target = self.describe_object(Class::DEF.oid, rule.ev_class, 0)?.ok_or(Error::InvalidCatalog)?;
                format!("rule {} on {target}", rule.rulename)
            }
            Oid(2606) => {
                let Some(c) = self.reader.get::<Constraint>(oid)? else { return Ok(None) };
                let name = quote(c.conname);
                if c.conrelid != Oid::INVALID {
                    let table = self.relation_label(c.conrelid)?.ok_or(Error::InvalidCatalog)?;
                    format!("constraint {name} on table {table}")
                } else {
                    format!("constraint {name} on type {}", self.format_type(c.contypid, None)?)
                }
            }
            Oid(1259) => {
                let Some(c) = self.reader.get::<Class>(oid)? else { return Ok(None) };
                let label = self.relation_label(oid)?.ok_or(Error::InvalidCatalog)?;
                let kind = match c.relkind.as_str() {
                    "v"=>"view", "i"|"I"=>"index", "S"=>"sequence",
                    "f"=>"foreign table", _=>"table",
                };
                if sub == 0 { format!("{kind} {label}") } else {
                    let Some(a) = self.reader.attributes(oid)?.into_iter().find(|a|a.attnum == sub) else {return Ok(None)};
                    format!("column {} of {kind} {label}", quote(a.attname))
                }
            }
            Oid(1255) => format!("function {}", self.object_name(Oid::REGPROCEDURE, oid)?),
            Oid(1247) => format!("type {}", self.format_type(oid, None)?),
            _ => return Err(Error::UnsupportedView),
        }))
    }

    pub fn constraint_definition(self, oid: Oid, pretty: bool) -> Result<Option<String>> {
        let Some(c) = self.reader.get::<Constraint>(oid)? else {
            return Ok(None);
        };
        let definition = match c.contype.as_str() {
            "x" => {
                let index = self.reader.require::<IndexEntry>(c.conindid)?;
                let columns = self.index_keys(&index, pretty)?;
                let (keys, included) = columns.split_at_checked(index.indnkeyatts.try_into()?).ok_or(Error::InvalidCatalog)?;
                let method = self.reader.require::<Class>(c.conindid)?.relam;
                let (method, keys) = match self.reader.index_access(method, &index)? {
                    crate::IndexAccess::GistExclusion(ops) => ("gist", keys.iter().zip(ops.operators())
                        .map(|(s, op)| format!("{s} WITH {}", op.symbol())).collect::<Vec<_>>()),
                    _ => ("btree", keys.iter().map(|s| format!("{s} WITH =")).collect()),
                };
                let mut text = format!("EXCLUDE USING {method} ({})", keys.join(", "));
                if !included.is_empty() {
                    text.push_str(&format!(" INCLUDE ({})", included.join(", ")));
                }
                if let Some(bytes) = index.indpred {
                    let expr = self.generation_expression(index.indrelid, bytes.as_bytes())?;
                    let condition = self.render_expression(index.indrelid, &expr, pretty)?;
                    text.push_str(&format!(" WHERE ({condition})"));
                }
                text
            }
            "n" if c.contypid != Oid::INVALID => "NOT NULL".into(),
            "c" if c.contypid != Oid::INVALID => {
                let expr = self.reader.domain_check(&c)?;
                let suffix = if c.convalidated == 0 { " NOT VALID" } else { "" };
                format!("CHECK ({}){suffix}", self.render_domain_check(&expr, pretty)?)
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
                    if let ("DELETE", Some(columns)) = (event, &c.confdelsetcols) {
                        sql.push_str(&format!(" ({})", names(c.conrelid, columns)?));
                    }
                }
                if c.condeferrable != 0 {
                    sql.push_str(" DEFERRABLE");
                    if c.condeferred != 0 {
                        sql.push_str(" INITIALLY DEFERRED");
                    }
                }
                if c.conenforced == 0 {
                    sql.push_str(" NOT ENFORCED");
                } else if c.convalidated == 0 {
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
                let nulls = if index.indnullsnotdistinct != 0 { " NULLS NOT DISTINCT" } else { "" };
                let columns = self.index_keys(&index, false)?;
                let (keys, included) = columns.split_at_checked(index.indnkeyatts.try_into()?).ok_or(Error::InvalidCatalog)?;
                let mut sql = format!("{kind}{nulls} ({})", keys.join(", "));
                if !included.is_empty() {
                    sql.push_str(&format!(" INCLUDE ({})", included.join(", ")));
                }
                sql
            }
            "n" => {
                let attr = self.reader.required_column(&c)?;
                let inherit = if c.connoinherit != 0 { " NO INHERIT" } else { "" };
                let valid = if c.convalidated == 0 { " NOT VALID" } else { "" };
                format!("NOT NULL {}{inherit}{valid}", identifier(&attr.attname))
            }
            _ => return Err(Error::InvalidCatalog),
        };
        let mut definition = definition;
        if matches!(c.contype.as_str(), "p" | "u" | "x") && c.condeferrable != 0 {
            definition.push_str(" DEFERRABLE");
            if c.condeferred != 0 { definition.push_str(" INITIALLY DEFERRED"); }
        }
        Ok(Some(definition))
    }
}

impl Resolver<'_, '_> {
    /// Report an internally owned column as its table. A leaf column is
    /// separately reportable unless an ancestor will be removed as a whole.
    pub(crate) fn type_dependents(self, oid: Oid) -> Result<Vec<String>> {
        Ok(self.type_dependents_except(oid, &|_| false)?.into_iter().map(|d| d.object).collect())
    }

    pub(crate) fn type_dependents_except(
        self, oid: Oid, explicit: &dyn Fn(ObjectAddress) -> bool,
    ) -> Result<Vec<crate::Dependent>> {
        use std::collections::BTreeSet;
        let r = self.reader;
        let mut tables = BTreeSet::new();
        let mut dependents = BTreeSet::new();
        let mut views = BTreeSet::new();
        let mut objects = Vec::new();
        for row in r.type_references(oid)? {
            let edge = row.edge()?;
            let column = edge.dependent;
            if edge.kind != DependencyKind::Normal || explicit(column) {
                continue;
            }
            if column.class_id == Constraint::DEF.oid {
                let check = r.require::<Constraint>(column.object_id)?;
                if check.contypid != Oid::INVALID && !explicit(ObjectAddress::row_type(check.contypid)) {
                    objects.push(format!("constraint {}", identifier(&check.conname)));
                }
                continue;
            }
            if column.class_id == Operator::DEF.oid {
                objects.push(self.operator_label(column.object_id)?);
                continue;
            }
            if column.class_id == Cast::DEF.oid {
                objects.push(self.cast_label(column.object_id)?);
                continue;
            }
            if column.class_id == Proc::DEF.oid {
                let function = self.object_name(Oid::REGPROCEDURE, column.object_id)?;
                objects.push(format!("function {function}"));
                continue;
            }
            if column.class_id == Statistics::DEF.oid {
                let stats = r.require::<Statistics>(column.object_id)?;
                objects.push(format!("statistics object {}", sql_types::postgres::identifier::quote(stats.stxname)));
                continue;
            }
            if column.class_id == TypeDefinition::DEF.oid {
                objects.push(format!("type {}", self.format_type(column.object_id, None)?));
                continue;
            }
            if column.class_id == Rewrite::DEF.oid {
                let rule = r.require::<Rewrite>(column.object_id)?;
                views.insert(rule.ev_class);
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
        for &view in &views {
            let name = self.relation_label(view)?.ok_or(Error::InvalidCatalog)?;
            objects.push(format!("view {name}"));
        }
        let mut objects = objects.into_iter().map(crate::Dependent::from).collect::<Vec<_>>();
        for column in dependents.into_iter().rev() {
            let table = column.parent();
            let class = r.require::<Class>(table.object_id)?;
            if explicit(class.declared_address()) || views.contains(&class.oid) {
                continue;
            }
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
                if !objects.iter().any(|d| d.object == label) {
                    objects.push(label.into());
                }
            } else {
                let key = (i64::from(class.oid) << 16) | i64::from(column.sub_id);
                let attr = r.require::<Attribute>(key)?;
                let kind = if class.relkind == "c" { "composite type" } else { "table" };
                let via = if attr.atttypid != oid {
                    Some(format!("type {}", self.format_type(attr.atttypid, None)?))
                } else {
                    None
                };
                objects.push(crate::Dependent {
                    object: format!("column {} of {kind} {name}", identifier(&attr.attname)),
                    via,
                });
            }
        }
        Ok(objects)
    }
}
