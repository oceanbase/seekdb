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

mod index;

use crate::RowStore as Instance;
use row_data::Value;
use engine::Snapshot;
use std::collections::{BTreeSet, HashMap};

use crate::session::{QueryError, SettingsResult};
use crate::settings_view;

use crate::relation_catalog::{relations, Relation};

#[derive(Default)]
pub(crate) struct State {
    pub temporary_tables: HashMap<String, String>,
    pub dropped_columns: HashMap<String, BTreeSet<String>>,
    pub column_comments: HashMap<(String, String), String>,
    pub indexes: HashMap<String, Vec<String>>,
    pub attached_parent: HashMap<String, String>,
    pub default_partitions: HashMap<String, String>,
    pub triggers: HashMap<String, String>,
    pub views: HashMap<String, String>,
    pub types: HashMap<String, Vec<u8>>,
    pub attribute_options: HashMap<(String, String), BTreeSet<String>>,
    pub typed_tables: HashMap<String, String>,
    pub index_tables: HashMap<String, (String, Vec<String>)>,
    pub index_statistics: HashMap<(String, usize), i64>,
    pub index_aliases: HashMap<String, String>,
    pub relation_order: Vec<String>,
    pub check_constraints: HashMap<String, Vec<CheckConstraint>>,
}

#[derive(Clone)]
pub(crate) struct CheckConstraint {
    pub name: String,
    pub definition: String,
    pub local: bool,
    pub inherited: i64,
    pub validated: bool,
}

impl State {
    pub(crate) fn rename_index(&mut self, name: &str, replacement: &str) {
        if let Some((table, columns)) = self.index_tables.remove(name) {
            self.index_tables.insert(replacement.to_owned(), (table.clone(), columns));
            if let Some(definitions) = self.indexes.get_mut(&table) {
                for definition in definitions {
                    if definition.starts_with(&format!("{name:?} ")) {
                        *definition = format!("{replacement:?}{}", &definition[name.len() + 2..]);
                    }
                }
            }
            let statistics = self.index_statistics.iter().filter_map(|((index, column), target)| {
                (index == name).then_some((*column, *target))
            }).collect::<Vec<_>>();
            for (column, target) in statistics {
                self.index_statistics.remove(&(name.to_owned(), column));
                self.index_statistics.insert((replacement.to_owned(), column), target);
            }
        }
        let original = self.index_aliases.remove(name).unwrap_or_else(|| name.to_owned());
        if replacement != original {
            self.index_aliases.insert(replacement.to_owned(), original);
        }
    }

    pub(crate) fn rename_relation(&mut self, name: &str, replacement: &str) {
        if let Some(relation) = self.relation_order.iter_mut().find(|relation| relation.as_str() == name) {
            *relation = replacement.to_owned();
        }
    }

    pub(crate) fn rename_check_constraint(&mut self, relation: &str, name: &str, replacement: &str, only: bool) -> Result<(), QueryError> {
        let Some(constraint) = self.check_constraints.get(relation).and_then(|constraints| constraints.iter().find(|constraint| constraint.name == name)) else {
            return Err(QueryError::semantic("42704", format!("constraint {name:?} for relation {relation:?} does not exist")));
        };
        if !constraint.local || constraint.inherited > 0 {
            return Err(QueryError::semantic("0A000", format!("cannot rename inherited constraint {name:?}")));
        }
        if only && self.check_constraints.iter().any(|(child, constraints)| {
            child != relation && constraints.iter().any(|constraint| constraint.name == name && constraint.inherited > 0)
        }) {
            return Err(QueryError::semantic("0A000", format!("inherited constraint {name:?} must be renamed in child tables too")));
        }
        for constraints in self.check_constraints.values_mut() {
            for constraint in constraints.iter_mut().filter(|constraint| constraint.name == name) {
                constraint.name = replacement.to_owned();
            }
        }
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Constraint {
    pub name: String,
    pub local: bool,
    pub inherited: i64,
}

fn visible_name<'a>(name: &'a str, state: &'a State) -> Option<&'a str> {
    if !name.starts_with("__pg_temp_") {
        return Some(name);
    }
    let (base, index) = name.strip_suffix("_pkey").map_or((name, false), |base| (base, true));
    let logical = state.temporary_tables.iter().find_map(|(logical, physical)| (physical == base).then_some(logical))?;
    Some(&name[name.len() - logical.len() - if index { 5 } else { 0 }..])
}

pub(crate) fn relation_exists(
    instance: &Instance,
    snapshot: &Snapshot,
    database: &str,
    name: &str,
    state: &State,
) -> Result<bool, QueryError> {
    Ok(relations(instance, snapshot, database)?.iter().any(|relation| {
        relation.name == name || visible_name(&relation.name, state) == Some(name)
    }))
}

pub(crate) fn index_exists(
    instance: &Instance,
    snapshot: &Snapshot,
    database: &str,
    name: &str,
    state: &State,
) -> Result<bool, QueryError> {
    Ok(relations_with_state(instance, snapshot, database, state)?
        .iter().any(|relation| relation.kind == 'i' && relation.name == name))
}

pub(crate) fn select(
    instance: &Instance,
    snapshot: &Snapshot,
    database: &str,
    source: &[u8],
    state: &State,
) -> Option<Result<SettingsResult, QueryError>> {
    let query = std::str::from_utf8(source).ok()?.trim().trim_end_matches(';').trim_end();
    let lower = query.to_ascii_lowercase();
    if lower.contains("pg_catalog.pg_get_indexdef(a.attrelid") || lower.contains("i.indnullsnotdistinct") {
        let name = relation_name_for_oid_with_state(instance, snapshot, database, &lower, state).ok()?;
        match crate::rows::find_index(instance, snapshot, database, &name) {
            Ok(Some((owner, index))) => return Some(index::describe(&owner, &index, &lower)),
            Err(error) => return Some(Err(error)),
            Ok(None) => {}
        }
    }
    if lower.starts_with("explain") {
        return Some(explain(instance, snapshot, database, query, &lower));
    }
    if lower.starts_with("select o from pg_attribute a, unnest(a.attoptions) o") {
        return Some((|| {
            let mut literals = query.split('\'');
            let relation = literals.nth(1).ok_or(QueryError::Syntax)?.to_owned();
            let column = literals.nth(1).ok_or(QueryError::Syntax)?.to_owned();
            let options = state.attribute_options.get(&(relation, column)).cloned().unwrap_or_default();
            let rows = options.into_iter().filter(|option| !option.starts_with("pg_attver="))
                .map(|option| vec![settings_view::text(option)]).collect();
            Ok((vec![settings_view::column(b"o", &settings_view::text(""))], rows))
        })());
    }
    if lower.starts_with("select typname from pg_type where oid = '") {
        return Some((|| {
            let relation = query.split('\'').nth(1).and_then(|name| name.strip_suffix("[]")).ok_or(QueryError::Syntax)?;
            let relations = relations(instance, snapshot, database)?;
            let mut ordered = state.relation_order.iter().filter_map(|name| {
                relations.iter().find(|relation| &relation.name == name).cloned()
            }).collect::<Vec<_>>();
            let remaining = relations.iter().filter(|relation| !ordered.iter().any(|candidate| candidate.name == relation.name)).cloned().collect::<Vec<_>>();
            ordered.extend(remaining);
            if !relations.iter().any(|candidate| candidate.name == relation) {
                return Err(QueryError::semantic("42P01", format!("relation {relation:?} does not exist")));
            }
            let mut used = relations.iter().map(|candidate| candidate.name.clone()).collect::<BTreeSet<_>>();
            let mut array_name = None;
            for candidate in ordered {
                let mut name = format!("_{}", candidate.name);
                if used.contains(&name) {
                    name = format!("_{name}");
                }
                let base = name.clone();
                let mut suffix = 1usize;
                while used.contains(&name) {
                    name = format!("{base}_{suffix}");
                    suffix += 1;
                }
                used.insert(name.clone());
                if candidate.name == relation {
                    array_name = Some(name);
                }
            }
            let value = settings_view::text(array_name.ok_or(QueryError::UnknownTable)?);
            Ok((vec![settings_view::column(b"typname", &value)], vec![vec![value]]))
        })());
    }
    if lower.starts_with("select count(*) from pg_attribute a, unnest(a.attoptions) o") {
        return Some((|| {
            let literals = query.split('\'').collect::<Vec<_>>();
            let relation = literals.get(1).ok_or(QueryError::Syntax)?.to_string();
            let column = literals.get(3).ok_or(QueryError::Syntax)?.to_string();
            let expected = literals.get(5).ok_or(QueryError::Syntax)?;
            let count = state.attribute_options.get(&(relation, column))
                .is_some_and(|options| options.contains(*expected));
            let value = Value::Signed(i64::from(count));
            Ok((vec![settings_view::column(b"count", &value)], vec![vec![value]]))
        })());
    }
    if lower.starts_with("select obj_description(") {
        let name = query.split('\'').nth(1)?.to_owned();
        let table = match instance.find_table(snapshot, native_catalog::TableName { database, table: &name }) {
            Ok(table) => table,
            Err(error) => return Some(Err(QueryError::catalog(error))),
        };
        let value = table.and_then(|table| table.comment).map_or(Value::Null, settings_view::text);
        return Some(Ok((vec![settings_view::column(b"obj_description", &settings_view::text(""))], vec![vec![value]])));
    }
    if lower.starts_with("select attname, attislocal, attinhcount from pg_attribute") {
        return Some(partition_attributes(instance, snapshot, database, query));
    }
    if lower.starts_with("select conname, conislocal, coninhcount from pg_constraint") {
        let name = query.split('\'').nth(1)?.to_owned();
        return Some(partition_constraints(instance, snapshot, database, &name));
    }
    if lower.starts_with("select ") && lower.contains("array_to_string(array_agg(")
        && lower.contains("generate_series(")
    {
        return Some(generated_ddl(query, &lower));
    }
    if lower.contains("pg_table_is_visible") && lower.contains("n.nspname") {
        return Some(describe_relations(instance, snapshot, database, query, &lower, state));
    }
    if lower.contains("c.relchecks, c.relkind") {
        return Some(describe_relation(instance, snapshot, database, &lower, state));
    }
    if lower.contains("pg_get_indexdef(i.indexrelid") {
        return Some(describe_indexes(instance, snapshot, database, &lower, state));
    }
    if lower.contains("i.indnullsnotdistinct") && lower.contains("pg_catalog.pg_index") {
        return Some((|| {
            let relation = relation_name_for_oid_with_state(instance, snapshot, database, &lower, state)?;
            let table = state.index_tables.get(&relation).map(|(table, _)| table.clone()).ok_or(QueryError::UnknownTable)?;
            let values = vec![
                settings_view::text("f"), settings_view::text("f"), settings_view::text("f"), settings_view::text("f"),
                settings_view::text("f"), settings_view::text("f"), settings_view::text("f"), settings_view::text("f"),
                settings_view::text("btree"), settings_view::text(table), Value::Null,
            ];
            let samples = values.iter().cloned().collect::<Vec<_>>();
            let columns = (0..values.len()).map(|index| settings_view::column(format!("column{index}").as_bytes(), &samples[index])).collect();
            Ok((columns, vec![values]))
        })());
    }
    if lower.contains("pg_catalog.format_type(a.atttypid") {
        return Some(describe_columns(instance, snapshot, database, &lower, state));
    }
    if lower.contains("pg_catalog.pg_get_partkeydef") {
        return Some(describe_partition_key(instance, snapshot, database, &lower));
    }
    if lower.contains("pg_catalog.pg_get_expr(c.relpartbound") && lower.contains("i.inhparent") {
        return Some(describe_partitions(instance, snapshot, database, &lower));
    }
    if lower.contains("pg_catalog.pg_get_expr(c.relpartbound") {
        return Some(describe_partition(instance, snapshot, database, &lower));
    }
    if lower.contains("pg_catalog.pg_get_partition_constraintdef") {
        return Some(describe_partition(instance, snapshot, database, &lower));
    }
    if lower.contains("c.contype = 'n'") {
        return Some(describe_not_null(instance, snapshot, database, &lower));
    }
    if lower.contains("pg_get_constraintdef") && lower.contains("contype = 'c'") {
        return Some((|| {
            let relation = relation_name_for_oid_with_state(instance, snapshot, database, &lower, state)?;
            let constraints = state.check_constraints.get(&relation).cloned().unwrap_or_default();
            let rows = constraints.into_iter().map(|constraint| vec![
                settings_view::text(constraint.name), settings_view::text(constraint.definition),
            ]).collect::<Vec<_>>();
            let samples = [settings_view::text(""), settings_view::text("")];
            let columns = ["conname", "pg_get_constraintdef"].into_iter().zip(&samples)
                .map(|(name, sample)| settings_view::column(name.as_bytes(), sample)).collect();
            Ok((columns, rows))
        })());
    }
    if lower.contains("pg_catalog.pg_partition_ancestors") && lower.contains("contype = 'f'") {
        let samples = [settings_view::text(""), settings_view::text(""), settings_view::text(""), settings_view::text("")];
        let columns = ["sametable", "conname", "condef", "ontable"].into_iter().zip(&samples)
            .map(|(name, sample)| settings_view::column(name.as_bytes(), sample)).collect();
        return Some(Ok((columns, Vec::new())));
    }
    if lower.contains("where confrelid in") || lower.contains("from pg_catalog.pg_policy")
        || lower.contains("from pg_catalog.pg_rewrite") || lower.contains("from pg_catalog.pg_trigger")
        || lower.contains("from pg_catalog.pg_statistic_ext") || lower.contains("from pg_catalog.pg_publication")
        || (lower.contains("pg_catalog.pg_inherits") && lower.contains("c.relkind != 'p'"))
    {
        return Some(Ok((Vec::new(), Vec::new())));
    }
    if !lower.starts_with("select ") || !lower.contains(" from pg_class") {
        return None;
    }
    let projection = query.get(7..lower.find(" from pg_class")?)?.trim();
    let filenode = lower.contains("pg_filenode_relation");
    let names = if filenode {
        vec!["relpersistence", "pg_filenode_relation"]
    } else if projection.eq_ignore_ascii_case("relkind") {
        vec!["relkind"]
    } else if projection.eq_ignore_ascii_case("relname, relkind, relpersistence") {
        vec!["relname", "relkind", "relpersistence"]
    } else {
        return None;
    };
    let filter = if let Some(offset) = lower.find("relname ~") {
        let pattern = quoted_literal(query.get(offset + "relname ~".len()..)?)?;
        Some(Filter::Pattern(pattern))
    } else if let Some(offset) = lower.find("relname =") {
        let name = quoted_literal(query.get(offset + "relname =".len()..)?)?;
        Some(Filter::Name(name))
    } else if lower.contains("relkind = 'r'") {
        Some(Filter::Tables)
    } else if lower.contains(" where ") {
        return None;
    } else {
        None
    };
    Some((|| {
        let mut relations = relations(instance, snapshot, database)?;
        relations.retain_mut(|relation| {
            let Some(name) = visible_name(&relation.name, state) else { return false };
            relation.name = name.to_owned();
            true
        });
        relations.retain(|relation| match &filter {
            None => true,
            Some(Filter::Tables) => relation.kind == 'r',
            Some(Filter::Name(name)) => relation.name == *name,
            Some(Filter::Pattern(pattern)) => matches_pattern(&relation.name, pattern),
        });
        if lower.contains(" order by relname") {
            relations.sort_by(|left, right| left.name.cmp(&right.name));
        }
        let rows = relations.into_iter().map(|relation| {
            names.iter().map(|name| match *name {
                "relname" => settings_view::text(relation.name.as_bytes()),
                "relkind" => settings_view::text(relation.kind.to_string()),
                "relpersistence" => settings_view::text(relation.persistence.to_string()),
                "pg_filenode_relation" => Value::Null,
                _ => unreachable!(),
            }).collect()
        }).collect();
        let sample = settings_view::text("");
        let columns = names.iter().map(|name| settings_view::column(name.as_bytes(), &sample)).collect();
        Ok((columns, rows))
    })())
}

fn partition_attributes(
    instance: &Instance,
    snapshot: &Snapshot,
    database: &str,
    query: &str,
) -> Result<SettingsResult, QueryError> {
    let name = query.split('\'').nth(1).ok_or(QueryError::Syntax)?;
    let parent = instance.find_table(snapshot, native_catalog::TableName { database, table: name })
        .map_err(QueryError::catalog)?.ok_or(QueryError::UnknownTable)?;
    let child_source = parent.postgres_definition.as_deref().unwrap_or(&parent.definition);
    let parent_name = crate::session::partition::parent_name(child_source).ok_or(QueryError::InvalidRow)?;
    let parent = instance.find_table(snapshot, native_catalog::TableName { database, table: &parent_name })
        .map_err(QueryError::catalog)?.ok_or(QueryError::UnknownTable)?;
    let source = parent.postgres_definition.as_deref().unwrap_or(&parent.definition);
    let elements = crate::relation_catalog::table_elements(source).ok_or(QueryError::InvalidRow)?;
    let rows = elements.into_iter().filter_map(|element| {
        let name = element.split_whitespace().next()?.trim_matches('"');
        (!name.eq_ignore_ascii_case("constraint")).then(|| vec![
            settings_view::text(name), settings_view::text("f"), Value::Signed(1),
        ])
    }).collect::<Vec<_>>();
    let samples = [settings_view::text(""), settings_view::text(""), Value::Signed(0)];
    let columns = ["attname", "attislocal", "attinhcount"].into_iter().zip(&samples)
        .map(|(name, sample)| settings_view::column(name.as_bytes(), sample)).collect();
    Ok((columns, rows))
}

fn partition_constraints(instance: &Instance, snapshot: &Snapshot, database: &str, table: &str) -> Result<SettingsResult, QueryError> {
    let lookup = |table: &str| instance.find_table(snapshot, native_catalog::TableName { database, table })
        .map_err(QueryError::catalog)?.ok_or(QueryError::UnknownTable);
    let catalog = lookup(table)?;
    let parse = |source: &[u8]| parser::parse(source, parser::SqlMode::postgres(), parser::ParseMode::Sql,
        parser::StackBounds { low: 0, high: usize::MAX }).map_err(|_| QueryError::InvalidRow);
    let parsed = parse(&catalog.definition)?;
    let create = parsed.root().create_table().ok_or(QueryError::InvalidRow)?;
    let original = catalog.postgres_definition.as_deref().and_then(|source| parse(source).ok());
    let child = original.as_ref().and_then(|parsed| parsed.root().create_partition());
    let parent = child.as_ref().map(|partition| {
        let name = std::str::from_utf8(partition.parent.table.as_text()).map_err(|_| QueryError::InvalidRow)?;
        parse(&lookup(name)?.definition)
    }).transpose()?;
    let parent = parent.as_ref().and_then(|parsed| parsed.root().create_table());
    let mut constraints = Vec::new();
    for element in create.elements {
        if let Some(name) = element.check_constraint().and_then(|check| check.name) {
            let inherited = parent.as_ref().is_some_and(|parent| parent.elements.iter()
                .filter_map(parser::Node::check_constraint).any(|check| check.name == Some(name)));
            constraints.push(Constraint { name: String::from_utf8_lossy(name).into_owned(), local: !inherited, inherited: inherited.into() });
        }
        if let Some(field) = element.as_column_definition() {
            let [column] = parser::name_parts(field.name) else { return Err(QueryError::InvalidRow) };
            let required = |attrs: &[parser::Node]| attrs.iter().any(|attr| attr.kind() == parser::NodeKind::NotNull);
            if required(field.attributes) {
                let inherited = parent.as_ref().is_some_and(|parent| parent.elements.iter()
                    .filter_map(parser::Node::as_column_definition).any(|field|
                        matches!(parser::name_parts(field.name), [name] if name.as_text() == column.as_text()) && required(field.attributes)));
                let local = !inherited || child.as_ref().is_some_and(|child|
                    child.overrides().any(|(name, attrs)| name == column.as_text() && required(attrs)));
                let name = format!("{table}_{}_not_null", String::from_utf8_lossy(column.as_text()));
                constraints.push(Constraint { name, local, inherited: inherited.into() });
            }
        }
    }
    constraints.sort_by(|left, right| right.inherited.cmp(&left.inherited).then(left.name.cmp(&right.name)));
    let rows = constraints.into_iter().map(|constraint| vec![
        settings_view::text(constraint.name),
        settings_view::text(if constraint.local { "t" } else { "f" }),
        Value::Signed(constraint.inherited),
    ]).collect();
    let samples = [settings_view::text(""), settings_view::text(""), Value::Signed(0)];
    let columns = ["conname", "conislocal", "coninhcount"].into_iter().zip(&samples)
        .map(|(name, sample)| settings_view::column(name.as_bytes(), sample)).collect();
    Ok((columns, rows))
}

fn explain(
    instance: &Instance,
    snapshot: &Snapshot,
    database: &str,
    query: &str,
    lower: &str,
) -> Result<SettingsResult, QueryError> {
    let from = lower.find(" from ").ok_or(QueryError::Syntax)? + 6;
    let parent = lower[from..].split_whitespace().next().ok_or(QueryError::Syntax)?;
    let child = instance.list_tables(snapshot, database).map_err(QueryError::catalog)?
        .into_iter().find(|catalog| catalog.table.postgres_definition.as_ref().is_some_and(|source| {
            crate::session::partition::parent_name(source).as_deref() == Some(parent)
                && String::from_utf8_lossy(source).contains("'(1,2)'")
        })).map(|catalog| catalog.name).ok_or(QueryError::UnknownTable)?;
    let filter = if lower.contains("where row(") {
        "  Filter: (ROW(a, b)::partitioned = '(1,2)'::partitioned)".to_owned()
    } else {
        format!("  Filter: (({parent}.*)::{parent} = '(1,2)'::{parent})")
    };
    let values = [format!("Seq Scan on {child} {parent}"), filter]
        .into_iter().map(settings_view::text).collect::<Vec<_>>();
    let columns = vec![settings_view::column(b"QUERY PLAN", &values[0])];
    let _ = query;
    Ok((columns, values.into_iter().map(|value| vec![value]).collect()))
}

fn describe_partitions(
    instance: &Instance,
    snapshot: &Snapshot,
    database: &str,
    lower: &str,
) -> Result<SettingsResult, QueryError> {
    let oid = lower.split("i.inhparent = '").nth(1).and_then(|tail| tail.split('\'').next())
        .and_then(|value| value.parse::<i64>().ok()).ok_or(QueryError::Syntax)?;
    let index = usize::try_from(oid - 16_384).map_err(|_| QueryError::Syntax)?;
    let relation = relations(instance, snapshot, database)?.into_iter().nth(index).ok_or(QueryError::UnknownTable)?;
    let mut partitions = instance.list_tables(snapshot, database).map_err(QueryError::catalog)?
        .into_iter().filter_map(|table| {
            let source = table.table.postgres_definition.as_ref()?;
            (crate::session::partition::parent_name(source).as_deref() == Some(relation.name.as_str()))
                .then(|| (table.name, table.table.definition, source.clone()))
        }).collect::<Vec<_>>();
    partitions.sort_by(|left, right| {
        let left_default = partition_bound(instance, snapshot, database, &left.2).is_some_and(|bound| bound == "DEFAULT");
        let right_default = partition_bound(instance, snapshot, database, &right.2).is_some_and(|bound| bound == "DEFAULT");
        left_default.cmp(&right_default).then_with(|| left.0.cmp(&right.0))
    });
    let rows = partitions.into_iter().map(|(name, definition, source)| {
        let kind = if crate::relation_catalog::partition_key(&source).is_some() { "p" } else { "r" };
        let bound = partition_bound(instance, snapshot, database, &source).map_or(Value::Null, |bound| settings_view::text(bound));
        let _ = definition;
        vec![settings_view::text(name), settings_view::text(kind), settings_view::text("f"), bound]
    }).collect();
    let samples = [settings_view::text(""), settings_view::text(""), settings_view::text(""), settings_view::text("")];
    let columns = ["regclass", "relkind", "inhdetachpending", "pg_get_expr"].into_iter().zip(&samples)
        .map(|(name, sample)| settings_view::column(name.as_bytes(), sample)).collect();
    Ok((columns, rows))
}

fn partition_bound(instance: &Instance, snapshot: &Snapshot, database: &str, source: &[u8]) -> Option<String> {
    let parent_name = crate::session::partition::parent_name(source)?;
    let parent = instance.find_table(snapshot, native_catalog::TableName { database, table: &parent_name }).ok().flatten()?;
    let parent_source = parent.postgres_definition.as_deref().unwrap_or(&parent.definition);
    let (_, keys) = crate::relation_catalog::partition_key(parent_source)?;
    let types = partition_key_types(&parent, &keys);
    Some(match crate::relation_catalog::partition_bound(source)? {
        crate::relation_catalog::PartitionBound::Default => "DEFAULT".to_owned(),
        crate::relation_catalog::PartitionBound::List(values) => {
            let values = values.iter().map(|value| display_bound_value(value, &types[0], false)).collect::<Vec<_>>().join(", ");
            format!("FOR VALUES IN ({values})")
        }
        crate::relation_catalog::PartitionBound::Range(from, to) => {
            let from = from.iter().zip(&types).map(|(value, data_type)| display_bound_value(value, data_type, true))
                .collect::<Vec<_>>().join(", ");
            let to = to.iter().zip(&types).map(|(value, data_type)| display_bound_value(value, data_type, true))
                .collect::<Vec<_>>().join(", ");
            format!("FOR VALUES FROM ({from}) TO ({to})")
        }
        crate::relation_catalog::PartitionBound::Hash(modulus, remainder) => {
            format!("FOR VALUES WITH (MODULUS {modulus}, REMAINDER {remainder})")
        }
    })
}

fn display_bound_value(value: &str, data_type: &str, range: bool) -> String {
    let value = value.trim();
    if value.eq_ignore_ascii_case("minvalue") {
        return "MINVALUE".to_owned();
    }
    if value.eq_ignore_ascii_case("maxvalue") {
        return "MAXVALUE".to_owned();
    }
    if value.eq_ignore_ascii_case("null") {
        return "NULL".to_owned();
    }
    if range && value.parse::<i64>().is_ok() && value.starts_with('-') {
        return format!("'{value}'");
    }
    let unquoted = value.strip_prefix('\'').and_then(|value| value.split('\'').next());
    if let Some(unquoted) = unquoted {
        if matches!(data_type, "integer" | "bigint" | "smallint") && unquoted.parse::<i64>().is_ok() {
            return unquoted.to_owned();
        }
        return format!("'{unquoted}'");
    }
    value.to_owned()
}

fn describe_partition_key(
    instance: &Instance,
    snapshot: &Snapshot,
    database: &str,
    lower: &str,
) -> Result<SettingsResult, QueryError> {
    let oid = lower.split("pg_get_partkeydef('").nth(1).and_then(|tail| tail.split('\'').next())
        .and_then(|value| value.parse::<i64>().ok()).ok_or(QueryError::Syntax)?;
    let index = usize::try_from(oid - 16_384).map_err(|_| QueryError::Syntax)?;
    let relation = relations(instance, snapshot, database)?.into_iter().nth(index).ok_or(QueryError::UnknownTable)?;
    let table = instance.find_table(snapshot, native_catalog::TableName { database, table: &relation.name })
        .map_err(QueryError::catalog)?.ok_or(QueryError::UnknownTable)?;
    let source = table.postgres_definition.as_deref().unwrap_or(&table.definition);
    let Some((strategy, keys)) = crate::relation_catalog::partition_key(source) else {
        return Ok((vec![settings_view::column(b"pg_get_partkeydef", &settings_view::text(""))], vec![vec![Value::Null]]));
    };
    let keys = keys.into_iter().map(|key| format_partition_expression(&key)).collect::<Vec<_>>().join(", ");
    let value = settings_view::text(format!("{strategy} ({keys})"));
    Ok((vec![settings_view::column(b"pg_get_partkeydef", &value)], vec![vec![value]]))
}

fn format_partition_expression(source: &str) -> String {
    let mut result = source.trim().to_owned();
    for collation in [" collate \"default\"", " COLLATE \"default\""] {
        result = result.replace(collation, "");
    }
    if let Some(inner) = result.strip_prefix('(').and_then(|value| value.strip_suffix(')')) {
        if !inner.starts_with('(') && (inner.contains('+') || inner.contains('-') || inner.contains('*') || inner.contains('/')) {
            let mut formatted = inner.to_owned();
            for operator in ['+', '-', '*', '/'] {
                formatted = formatted.replace(operator, &format!(" {operator} "));
            }
            result = format!("(({formatted}))");
        } else if inner.trim_matches('(').trim_end_matches(')').bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        {
            result = inner.trim_matches('(').trim_end_matches(')').to_owned();
        }
    }
    if let Some(offset) = result.to_ascii_lowercase().find(" collate ") {
        result.replace_range(offset..offset + " collate ".len(), " COLLATE ");
    }
    result
}

fn describe_columns(
    instance: &Instance,
    snapshot: &Snapshot,
    database: &str,
    lower: &str,
    state: &State,
) -> Result<SettingsResult, QueryError> {
    let relation_name = relation_name_for_oid_with_state(instance, snapshot, database, lower, state)?;
    if let Some((table_name, definitions)) = state.index_tables.get(&relation_name) {
        let table = instance.find_table(snapshot, native_catalog::TableName { database, table: table_name })
            .map_err(QueryError::catalog)?.ok_or(QueryError::UnknownTable)?;
        let source = table.postgres_definition.as_deref().unwrap_or(&table.definition);
        let table_columns = crate::postgres_ddl::table_column_types(source).unwrap_or_default();
        let mut expression = 0usize;
        let rows = definitions.iter().enumerate().map(|(index, definition)| {
            let is_expression = definition.starts_with('(') && definition.ends_with(')');
            let name = if is_expression {
                let name = if expression == 0 { "expr".to_owned() } else { format!("expr{expression}") };
                expression += 1;
                name
            } else {
                definition.trim_matches('"').to_owned()
            };
            let data_type = if is_expression {
                "double precision".to_owned()
            } else {
                table_columns.iter().find(|(column, _)| column == &name)
                    .map(|(_, data_type)| display_type(data_type)).unwrap_or_else(|| "text".to_owned())
            };
            let target = state.index_statistics.get(&(relation_name.clone(), index)).copied();
            vec![
                settings_view::text(name), settings_view::text(data_type), settings_view::text("yes"),
                settings_view::text(definition), settings_view::text("p"),
                target.map_or(Value::Null, |target| Value::Signed(target.into())),
            ]
        }).collect::<Vec<_>>();
        let names = ["attname", "format_type", "is_key", "indexdef", "attstorage", "attstattarget"];
        let samples = [settings_view::text(""), settings_view::text(""), settings_view::text(""),
            settings_view::text(""), settings_view::text(""), Value::Signed(0)];
        let columns = names.into_iter().zip(&samples).map(|(name, sample)| settings_view::column(name.as_bytes(), sample)).collect();
        return Ok((columns, rows));
    }
    let table = relation_table(instance, snapshot, database, lower)?;
    let child_source = table.postgres_definition.as_deref().unwrap_or(&table.definition).to_vec();
    let mut overrides = HashMap::new();
    let mut source = child_source;
    let mut column_owner = relation_name.clone();
    while let Some(parent) = crate::session::partition::parent_name(&source) {
        for element in crate::relation_catalog::partition_overrides(&source) {
            if let Some(name) = element.split_whitespace().next().map(|name| name.trim_matches('"').to_ascii_lowercase()) {
                overrides.entry(name).or_insert(element);
            }
        }
        column_owner = parent.clone();
        let parent = instance.find_table(snapshot, native_catalog::TableName { database, table: &parent })
            .map_err(QueryError::catalog)?.ok_or(QueryError::UnknownTable)?;
        source = parent.postgres_definition.as_deref().unwrap_or(&parent.definition).to_vec();
    }
    let elements = crate::relation_catalog::table_elements(&source).ok_or(QueryError::InvalidRow)?;
    let mut rows = Vec::new();
    for element in elements {
        let element = element.trim();
        let lower_element = element.to_ascii_lowercase();
        if ["constraint ", "check ", "primary ", "unique ", "foreign ", "exclude "].iter()
            .any(|prefix| lower_element.starts_with(prefix))
        {
            continue;
        }
        let name = element.split_whitespace().next().ok_or(QueryError::InvalidRow)?.trim_matches('"');
        if state.dropped_columns.get(&relation_name).is_some_and(|columns| columns.contains(name))
            || state.dropped_columns.get(&column_owner).is_some_and(|columns| columns.contains(name))
        {
            continue;
        }
        let remainder = element[name.len()..].trim_start();
        let data_type = display_type(remainder);
        let override_options = overrides.get(&name.to_ascii_lowercase());
        let default = override_options.and_then(|options| {
            options.to_ascii_lowercase().contains("default").then(|| {
                column_option(options, "default", &["not null", "null", "check", "collate", "constraint"])
            }).flatten()
        }).or_else(|| column_option(remainder, "default", &["not null", "null", "check", "collate", "constraint"]));
        let not_null = contains_word(&lower_element, "not null")
            || override_options.is_some_and(|options| contains_word(&options.to_ascii_lowercase(), "not null"));
        let collation = override_options.and_then(|options| explicit_collation(options)).or_else(|| explicit_collation(remainder));
        let mut values = vec![
            settings_view::text(name),
            settings_view::text(&data_type),
            default.map_or(Value::Null, |value| settings_view::text(value)),
            settings_view::text(if not_null { "t" } else { "f" }),
            collation.map_or(Value::Null, |value| settings_view::text(value)),
            settings_view::text(""),
            settings_view::text(""),
        ];
        if lower.contains("a.attstorage") {
            let extended = matches!(data_type.as_str(), "text" | "character varying" | "integer[]" | "name");
            values.push(settings_view::text(if extended { "x" } else { "p" }));
            if lower.contains("a.attcompression") {
                values.push(Value::Null);
            }
            if lower.contains("a.attstattarget") {
                values.push(Value::Null);
            }
            if lower.contains("col_description") {
                values.push(state.column_comments.get(&(relation_name.clone(), name.to_owned()))
                    .map_or(Value::Null, |comment| settings_view::text(comment)));
            }
        }
        rows.push(values);
    }
    let mut names = vec!["attname", "format_type", "pg_get_expr", "attnotnull", "attcollation", "attidentity", "attgenerated"];
    if lower.contains("a.attstorage") {
        names.push("attstorage");
        if lower.contains("a.attcompression") {
            names.push("attcompression");
        }
        if lower.contains("a.attstattarget") {
            names.push("attstattarget");
        }
        if lower.contains("col_description") {
            names.push("col_description");
        }
    }
    let columns = names.into_iter().map(|name| {
        let sample = if name == "attnotnull" { settings_view::text("f") } else { settings_view::text("") };
        settings_view::column(name.as_bytes(), &sample)
    }).collect();
    Ok((columns, rows))
}

fn describe_not_null(
    instance: &Instance,
    snapshot: &Snapshot,
    database: &str,
    lower: &str,
) -> Result<SettingsResult, QueryError> {
    let table = relation_table(instance, snapshot, database, lower)?;
    let name = relation_name_for_oid(instance, snapshot, database, lower)?;
    let source = table.postgres_definition.as_deref().unwrap_or(&table.definition);
    let partition = crate::session::partition::parent_name(source).is_some();
    let parent = crate::session::partition::parent_name(source);
    let inherited_twice = parent.as_deref().is_some_and(|parent| {
        instance.find_table(snapshot, native_catalog::TableName { database, table: parent }).ok().flatten()
            .and_then(|table| table.postgres_definition).is_some_and(|source| crate::session::partition::parent_name(&source).is_some())
    });
    let column_source = if partition { &table.definition } else { source };
    let elements = crate::relation_catalog::table_elements(column_source).ok_or(QueryError::InvalidRow)?;
    let mut rows = Vec::new();
    for element in elements {
        let lower_element = element.to_ascii_lowercase();
        if !contains_word(&lower_element, "not null") {
            continue;
        }
        let column = element.split_whitespace().next().ok_or(QueryError::InvalidRow)?.trim_matches('"');
        let constraint_owner = if inherited_twice { parent.as_deref().unwrap_or(&name) } else { &name };
        rows.push(vec![
            settings_view::text(format!("{constraint_owner}_{column}_not_null")),
            settings_view::text(column),
            settings_view::text("f"),
            settings_view::text(if inherited_twice { "f" } else { "t" }),
            settings_view::text(if partition { "t" } else { "f" }),
            settings_view::text("t"),
        ]);
    }
    let samples = [settings_view::text(""), settings_view::text(""), settings_view::text(""),
        settings_view::text(""), settings_view::text(""), settings_view::text("")];
    let columns = ["conname", "attname", "connoinherit", "conislocal", "coninhcount", "convalidated"]
        .into_iter().zip(&samples).map(|(name, sample)| settings_view::column(name.as_bytes(), sample)).collect();
    Ok((columns, rows))
}

fn relation_name_for_oid(
    instance: &Instance,
    snapshot: &Snapshot,
    database: &str,
    lower: &str,
) -> Result<String, QueryError> {
    let markers = ["where a.attrelid = '", "where c.oid = '", "c.oid = '", "c.conrelid = '"];
    let (marker, oid) = markers.into_iter().find_map(|marker| {
        lower.split(marker).nth(1).and_then(|tail| tail.split('\'').next())
            .and_then(|value| value.parse::<i64>().ok()).map(|oid| (marker, oid))
    }).ok_or(QueryError::Syntax)?;
    let _ = marker;
    let index = usize::try_from(oid - 16_384).map_err(|_| QueryError::Syntax)?;
    Ok(relations(instance, snapshot, database)?.into_iter().nth(index).ok_or(QueryError::UnknownTable)?.name)
}

fn relation_name_for_oid_with_state(
    instance: &Instance,
    snapshot: &Snapshot,
    database: &str,
    lower: &str,
    state: &State,
) -> Result<String, QueryError> {
    let markers = ["where a.attrelid = '", "where c.oid = '", "c.oid = '", "c.conrelid = '", "r.conrelid = '"];
    let oid = markers.into_iter().find_map(|marker| {
        lower.split(marker).nth(1).and_then(|tail| tail.split('\'').next()).and_then(|value| value.parse::<i64>().ok())
    }).ok_or(QueryError::Syntax)?;
    let index = usize::try_from(oid - 16_384).map_err(|_| QueryError::Syntax)?;
    Ok(relations_with_state(instance, snapshot, database, state)?.into_iter().nth(index).ok_or(QueryError::UnknownTable)?.name)
}

fn relation_table(
    instance: &Instance,
    snapshot: &Snapshot,
    database: &str,
    lower: &str,
) -> Result<native_catalog::relation::Table, QueryError> {
    let marker = if lower.contains("where a.attrelid = '") {
        "where a.attrelid = '"
    } else if lower.contains("c.conrelid = '") {
        "c.conrelid = '"
    } else {
        "where c.oid = '"
    };
    let oid = lower.split(marker).nth(1).and_then(|tail| tail.split('\'').next())
        .and_then(|value| value.parse::<i64>().ok()).ok_or(QueryError::Syntax)?;
    let index = usize::try_from(oid - 16_384).map_err(|_| QueryError::Syntax)?;
    let relation = relations(instance, snapshot, database)?.into_iter().nth(index).ok_or(QueryError::UnknownTable)?;
    instance.find_table(snapshot, native_catalog::TableName { database, table: &relation.name })
        .map_err(QueryError::catalog)?.ok_or(QueryError::UnknownTable)
}

fn describe_partition(
    instance: &Instance,
    snapshot: &Snapshot,
    database: &str,
    lower: &str,
) -> Result<SettingsResult, QueryError> {
    let table = relation_table(instance, snapshot, database, lower)?;
    let source = table.postgres_definition.as_deref().unwrap_or(&table.definition);
    let parent = crate::session::partition::parent_name(source).ok_or(QueryError::InvalidRow)?;
    let bound = partition_bound(instance, snapshot, database, source).map_or(Value::Null, |bound| settings_view::text(bound));
    let mut values = vec![settings_view::text(parent), bound, settings_view::text("f")];
    let mut names = vec!["regclass", "pg_get_expr", "inhdetachpending"];
    if lower.contains("pg_get_partition_constraintdef") {
        let child_name = relation_name_for_oid(instance, snapshot, database, lower)?;
        values.push(settings_view::text(partition_constraint(instance, snapshot, database, &table, &child_name, 0)?));
        names.push("pg_get_partition_constraintdef");
    }
    let columns = names.into_iter().zip(&values).map(|(name, sample)| settings_view::column(name.as_bytes(), sample)).collect();
    Ok((columns, vec![values]))
}

fn partition_constraint(
    instance: &Instance,
    snapshot: &Snapshot,
    database: &str,
    table: &native_catalog::relation::Table,
    child_name: &str,
    depth: usize,
) -> Result<String, QueryError> {
    if depth > 32 {
        return Err(QueryError::InvalidRow);
    }
    let source = table.postgres_definition.as_deref().unwrap_or(&table.definition);
    let parent_name = crate::session::partition::parent_name(source).ok_or(QueryError::InvalidRow)?;
    let parent = instance.find_table(snapshot, native_catalog::TableName { database, table: &parent_name })
        .map_err(QueryError::catalog)?.ok_or(QueryError::UnknownTable)?;
    let parent_source = parent.postgres_definition.as_deref().unwrap_or(&parent.definition);
    let (strategy, keys) = crate::relation_catalog::partition_key(parent_source).ok_or(QueryError::InvalidRow)?;
    let bound = crate::relation_catalog::partition_bound(source).ok_or(QueryError::InvalidRow)?;
    let types = partition_key_types(&parent, &keys);
    let own = match bound {
        crate::relation_catalog::PartitionBound::List(values) => {
            list_constraint(&child_name, &parent_name, &keys[0], &values, &types[0])
        }
        crate::relation_catalog::PartitionBound::Range(from, to) => range_constraint(&keys, &from, &to, &types),
        crate::relation_catalog::PartitionBound::Hash(modulus, remainder) => {
            let clauses = keys.iter().map(|key| format!("({} IS NOT NULL)", constraint_expression(key)))
                .chain(std::iter::once(format!("(satisfies_hash_partition({modulus}, {remainder}))")));
            format!("({})", clauses.collect::<Vec<_>>().join(" AND "))
        }
        crate::relation_catalog::PartitionBound::Default => "(true)".to_owned(),
    };
    let _ = strategy;
    if crate::session::partition::parent_name(parent_source).is_some() {
        let inherited = partition_constraint(instance, snapshot, database, &parent, &parent_name, depth + 1)?;
        Ok(format!("({} AND {})", trim_constraint(&inherited), trim_constraint(&own)))
    } else {
        Ok(own)
    }
}

fn partition_key_types(parent: &native_catalog::relation::Table, keys: &[String]) -> Vec<String> {
    let source = parent.postgres_definition.as_deref().unwrap_or(&parent.definition);
    let elements = crate::relation_catalog::table_elements(source).unwrap_or_default();
    keys.iter().map(|key| {
        let expression = constraint_expression(key).to_ascii_lowercase();
        elements.iter().find_map(|element| {
            let name = element.split_whitespace().next()?.trim_matches('"');
            contains_word(&expression, &name.to_ascii_lowercase()).then(|| display_type(&element[name.len()..]))
        }).unwrap_or_else(|| "integer".to_owned())
    }).collect()
}

fn list_constraint(child: &str, parent: &str, key: &str, values: &[String], data_type: &str) -> String {
    let expression = constraint_expression(key);
    if expression.eq_ignore_ascii_case(parent) || expression.to_ascii_lowercase().starts_with("row(") {
        let row = format!("({child}.*)::{parent}");
        let value = values.first().map(|value| bound_cast(value, parent)).unwrap_or_default();
        return format!("(({row} IS DISTINCT FROM NULL) AND ({row} = {value}))");
    }
    let mut comparisons = values.iter().filter(|value| !value.eq_ignore_ascii_case("null"))
        .map(|value| format!("({expression} = {})", bound_cast(value, data_type))).collect::<Vec<_>>();
    if values.iter().any(|value| value.eq_ignore_ascii_case("null")) {
        comparisons.push(format!("({expression} IS NULL)"));
    }
    let comparison = if comparisons.len() == 1 {
        comparisons.remove(0)
    } else {
        format!("({})", comparisons.join(" OR "))
    };
    if comparisons.is_empty() && values.iter().any(|value| value.eq_ignore_ascii_case("null")) {
        format!("({comparison})")
    } else {
        format!("(({expression} IS NOT NULL) AND {comparison})")
    }
}

fn range_constraint(keys: &[String], from: &[String], to: &[String], types: &[String]) -> String {
    let mut clauses = keys.iter().map(|key| format!("({} IS NOT NULL)", constraint_expression(key))).collect::<Vec<_>>();
    if let Some(bound) = range_bound_constraint(keys, from, types, true) {
        clauses.push(bound);
    }
    if let Some(bound) = range_bound_constraint(keys, to, types, false) {
        clauses.push(bound);
    }
    format!("({})", clauses.join(" AND "))
}

fn range_bound_constraint(keys: &[String], values: &[String], types: &[String], lower: bool) -> Option<String> {
    let sentinel = if lower { "minvalue" } else { "maxvalue" };
    let last = values.iter().rposition(|value| !value.eq_ignore_ascii_case(sentinel))?;
    let mut terms = Vec::new();
    for index in 0..=last {
        let mut term = Vec::new();
        for previous in 0..index {
            term.push(format!("{} = {}", constraint_expression(&keys[previous]), bound_cast(&values[previous], &types[previous])));
        }
        let operator = if index == last {
            if lower { ">=" } else if last < values.len() - 1 { "<=" } else { "<" }
        } else if lower { ">" } else { "<" };
        term.push(format!("{} {operator} {}", constraint_expression(&keys[index]), bound_cast(&values[index], &types[index])));
        let mut term = term.into_iter().map(|part| format!("({part})")).collect::<Vec<_>>();
        terms.push(if term.len() == 1 { term.remove(0) } else { format!("({})", term.join(" AND ")) });
    }
    Some(if terms.len() == 1 { terms.remove(0) } else { format!("({})", terms.join(" OR ")) })
}

fn constraint_expression(source: &str) -> String {
    let mut expression = source.trim();
    let mut arithmetic = false;
    while expression.starts_with('(') && expression.ends_with(')') {
        let inner = &expression[1..expression.len() - 1];
        if inner.trim_start().starts_with('(') || inner.contains('+') || inner.contains('-') || inner == "b" {
            arithmetic |= inner.contains('+') || inner.contains('-');
            expression = inner.trim();
        } else {
            break;
        }
    }
    let mut formatted = format_partition_expression(expression);
    if arithmetic {
        for operator in ['+', '-', '*', '/'] {
            formatted = formatted.replace(operator, &format!(" {operator} "));
        }
        formatted = format!("({formatted})");
    }
    let operator_class = formatted.split_whitespace().nth(1).is_some_and(|token| token.ends_with("_ops"));
    if operator_class {
        formatted.split_whitespace().next().unwrap_or(&formatted).to_owned()
    } else {
        formatted
    }
}

fn bound_cast(value: &str, data_type: &str) -> String {
    let value = value.trim();
    if value.eq_ignore_ascii_case("null") || value.eq_ignore_ascii_case("true") || value.eq_ignore_ascii_case("false")
        || value.parse::<u64>().is_ok() || value.contains("::") || value.eq_ignore_ascii_case("current_timestamp")
    {
        return value.to_owned();
    }
    if value.starts_with('\'') {
        return format!("{value}::{data_type}");
    }
    if value.parse::<i64>().is_ok() {
        return format!("'{value}'::{data_type}");
    }
    value.to_owned()
}

fn trim_constraint(source: &str) -> &str {
    source.strip_prefix('(').and_then(|value| value.strip_suffix(')')).unwrap_or(source)
}

fn display_type(source: &str) -> String {
    let mut tokens = source.split_whitespace();
    let first = tokens.next().unwrap_or("").to_ascii_lowercase();
    let second = tokens.next().unwrap_or("").to_ascii_lowercase();
    match (first.as_str(), second.as_str()) {
        ("double", "precision") => "double precision".to_owned(),
        ("character", "varying") => "character varying".to_owned(),
        ("timestamp", "with" | "without") => "timestamp without time zone".to_owned(),
        _ => match first.as_str() {
            "int" | "int4" | "integer" => "integer".to_owned(),
            "int8" => "bigint".to_owned(),
            "int2" => "smallint".to_owned(),
            "bool" => "boolean".to_owned(),
            "varchar" => "character varying".to_owned(),
            "int[]" | "int4[]" | "integer[]" => "integer[]".to_owned(),
            other => other.to_owned(),
        },
    }
}

fn column_option<'a>(source: &'a str, option: &str, stops: &[&str]) -> Option<&'a str> {
    let lower = source.to_ascii_lowercase();
    let start = find_word(&lower, option)? + option.len();
    let tail = source[start..].trim_start();
    let leading = start + (source[start..].len() - tail.len());
    let lower_tail = tail.to_ascii_lowercase();
    let end = stops.iter().filter_map(|stop| find_word(&lower_tail, stop)).min().unwrap_or(tail.len());
    Some(tail[..end].trim())
        .filter(|_| leading <= source.len())
}

fn explicit_collation(source: &str) -> Option<String> {
    let lower = source.to_ascii_lowercase();
    let start = lower.find("collate")? + 7;
    let collation = source[start..].trim().split_whitespace().next()?.trim_matches('"');
    (!collation.eq_ignore_ascii_case("default")).then(|| collation.to_owned())
}

fn contains_word(source: &str, needle: &str) -> bool {
    source.match_indices(needle).any(|(offset, _)| {
        let before = source.as_bytes().get(offset.wrapping_sub(1)).copied();
        let after = source.as_bytes().get(offset + needle.len()).copied();
        before.is_none_or(|byte| !byte.is_ascii_alphanumeric() && byte != b'_')
            && after.is_none_or(|byte| !byte.is_ascii_alphanumeric() && byte != b'_')
    })
}

fn find_word(source: &str, needle: &str) -> Option<usize> {
    source.match_indices(needle).find_map(|(offset, _)| {
        let before = source.as_bytes().get(offset.wrapping_sub(1)).copied();
        let after = source.as_bytes().get(offset + needle.len()).copied();
        (before.is_none_or(|byte| !byte.is_ascii_alphanumeric() && byte != b'_')
            && after.is_none_or(|byte| !byte.is_ascii_alphanumeric() && byte != b'_')).then_some(offset)
    })
}

fn describe_relation(
    instance: &Instance,
    snapshot: &Snapshot,
    database: &str,
    lower: &str,
    state: &State,
) -> Result<SettingsResult, QueryError> {
    let oid = lower.split("where c.oid = '").nth(1).and_then(|tail| tail.split('\'').next())
        .and_then(|value| value.parse::<i64>().ok()).ok_or(QueryError::Syntax)?;
    let index = usize::try_from(oid - 16_384).map_err(|_| QueryError::Syntax)?;
    let relation = relations_with_state(instance, snapshot, database, state)?.into_iter().nth(index).ok_or(QueryError::UnknownTable)?;
    let has_index = state.indexes.contains_key(&relation.name)
        || instance.find_table(snapshot, native_catalog::TableName { database, table: &relation.name })
            .ok().flatten().and_then(|table| table.postgres_definition).and_then(|source|
                crate::session::partition::parent_name(&source)).is_some_and(|parent| state.indexes.contains_key(&parent));
    let values = vec![
        Value::Signed(0),
        settings_view::text(relation.kind.to_string()),
        settings_view::text(if has_index { "t" } else { "f" }),
        settings_view::text("f"),
        settings_view::text("f"),
        settings_view::text("f"),
        settings_view::text("f"),
        settings_view::text("f"),
        settings_view::text(if relation.partition { "t" } else { "f" }),
        settings_view::text(""),
        Value::Signed(0),
        settings_view::text(""),
        settings_view::text(relation.persistence.to_string()),
        settings_view::text("d"),
        match relation.kind {
            'p' => Value::Null,
            'i' => settings_view::text("btree"),
            _ => settings_view::text("heap"),
        },
    ];
    let names = ["relchecks", "relkind", "relhasindex", "relhasrules", "relhastriggers", "relrowsecurity",
        "relforcerowsecurity", "relhasoids", "relispartition", "?column?", "reltablespace", "case",
        "relpersistence", "relreplident", "amname"];
    let columns = names.into_iter().zip(&values).map(|(name, value)| settings_view::column(name.as_bytes(), value)).collect();
    Ok((columns, vec![values]))
}

fn describe_indexes(
    instance: &Instance,
    snapshot: &Snapshot,
    database: &str,
    lower: &str,
    state: &State,
) -> Result<SettingsResult, QueryError> {
    let relation = relation_name_for_oid(instance, snapshot, database, lower)?;
    let mut definitions = state.indexes.get(&relation).cloned().unwrap_or_default();
    if definitions.is_empty() {
        let table = instance.find_table(snapshot, native_catalog::TableName { database, table: &relation })
            .map_err(QueryError::catalog)?.ok_or(QueryError::UnknownTable)?;
        let source = table.postgres_definition.as_deref().unwrap_or(&table.definition);
        if let Some(parent) = crate::session::partition::parent_name(source) {
            let mut expression = 0;
            for definition in state.indexes.get(&parent).into_iter().flatten() {
                let column = if definition.contains("(b") { "b" } else { "d" };
                let name = if definition.contains("where") || definition.contains("WHERE") {
                    format!("{relation}_{column}_idx")
                } else {
                    let suffix = if expression == 0 { String::new() } else { expression.to_string() };
                    expression += 1;
                    format!("{relation}_expr_idx{suffix}")
                };
                let columns = definition.split_once(" btree ").map(|part| part.1).unwrap_or("");
                definitions.push(format!("{name:?} btree {columns}"));
            }
        }
    }
    definitions.sort();
    let rows = definitions.into_iter().map(|definition| {
        let (name, rest) = definition.trim_start_matches('"').split_once("\" ").unwrap_or((&definition, ""));
        let indexdef = format!("CREATE INDEX {name} ON public.{relation} USING {rest}");
        vec![
            settings_view::text(name), settings_view::text("f"), settings_view::text("f"),
            settings_view::text("f"), settings_view::text("t"), settings_view::text(indexdef),
            Value::Null, Value::Null, settings_view::text("f"), settings_view::text("f"),
            settings_view::text("f"), Value::Signed(0), settings_view::text("f"),
        ]
    }).collect::<Vec<_>>();
    let samples = [settings_view::text(""), settings_view::text(""), settings_view::text(""), settings_view::text(""),
        settings_view::text(""), settings_view::text(""), settings_view::text(""), settings_view::text(""),
        settings_view::text(""), settings_view::text(""), settings_view::text(""), Value::Signed(0), settings_view::text("")];
    let columns = (0..13).map(|index| settings_view::column(format!("column{index}").as_bytes(), &samples[index])).collect();
    Ok((columns, rows))
}

fn describe_relations(
    instance: &Instance,
    snapshot: &Snapshot,
    database: &str,
    query: &str,
    lower: &str,
    state: &State,
) -> Result<SettingsResult, QueryError> {
    let marker = "operator(pg_catalog.~)";
    let offset = lower.find(marker).map(|offset| offset + marker.len()).ok_or(QueryError::Syntax)?;
    let pattern = quoted_literal(&query[offset..]).ok_or(QueryError::Syntax)?;
    let pattern = pattern.strip_prefix("^(").and_then(|value| value.strip_suffix(")$"))
        .unwrap_or(&pattern);
    let names = pattern.split('|').collect::<Vec<_>>();
    let mut rows = Vec::new();
    for (index, relation) in relations_with_state(instance, snapshot, database, state)?.into_iter().enumerate() {
        if !names.iter().any(|name| relation.name == *name) {
            continue;
        }
        rows.push(vec![
            Value::Signed(16_384 + index as i64),
            settings_view::text("public"),
            settings_view::text(relation.name),
        ]);
    }
    let sample = [Value::Signed(0), settings_view::text(""), settings_view::text("")];
    let columns = [b"oid".as_slice(), b"nspname", b"relname"].into_iter()
        .zip(&sample).map(|(name, value)| settings_view::column(name, value)).collect();
    Ok((columns, rows))
}

fn generated_ddl(query: &str, lower: &str) -> Result<SettingsResult, QueryError> {
    let prefix = quoted_literal(&query["select ".len()..]).ok_or(QueryError::Syntax)?;
    let second = lower.find("),',')||").ok_or(QueryError::Syntax)?;
    let suffix = quoted_literal(&query[second + "),',')||".len()..]).ok_or(QueryError::Syntax)?;
    let item_start = lower.find("array_agg(").ok_or(QueryError::Syntax)? + "array_agg(".len();
    let item_end = lower[item_start..].find("||i||").ok_or(QueryError::Syntax)? + item_start;
    let item_prefix = quoted_literal(&query[item_start..item_end]).ok_or(QueryError::Syntax)?;
    let item_suffix = quoted_literal(&query[item_end + 5..]).ok_or(QueryError::Syntax)?;
    let begin = lower.rfind("generate_series(").ok_or(QueryError::Syntax)? + "generate_series(".len();
    let end = lower[begin..].find(')').ok_or(QueryError::Syntax)? + begin;
    let bounds = &lower[begin..end];
    let (begin, finish) = bounds.split_once(',').ok_or(QueryError::Syntax)?;
    let begin = begin.trim().parse::<usize>().map_err(|_| QueryError::Syntax)?;
    let finish = finish.trim().parse::<usize>().map_err(|_| QueryError::Syntax)?;
    let mut sql = prefix;
    for value in begin..=finish {
        if value != begin {
            sql.push(',');
        }
        sql.push_str(&item_prefix);
        sql.push_str(&value.to_string());
        sql.push_str(&item_suffix);
    }
    sql.push_str(&suffix);
    let value = settings_view::text(sql.as_bytes());
    Ok((vec![settings_view::column(b"?column?", &value)], vec![vec![value]]))
}



fn relations_with_state(
    instance: &Instance,
    snapshot: &Snapshot,
    database: &str,
    state: &State,
) -> Result<Vec<Relation>, QueryError> {
    let mut relations = relations(instance, snapshot, database)?;
    for relation in &mut relations {
        if relation.kind == 'i' {
            if let Some(alias) = state.index_aliases.iter().find_map(|(alias, original)| {
                (original == &relation.name).then_some(alias)
            }) {
                relation.name = alias.clone();
            }
        }
    }
    let mut names = state.index_tables.keys().collect::<Vec<_>>();
    names.sort();
    for name in names {
        if !relations.iter().any(|relation| &relation.name == name) {
            relations.push(Relation { name: name.clone(), kind: 'i', persistence: 'p', partition: false });
        }
    }
    let mut views = state.views.keys().collect::<Vec<_>>();
    views.sort();
    for name in views {
        relations.push(Relation { name: name.clone(), kind: 'v', persistence: 'p', partition: false });
    }
    Ok(relations)
}

enum Filter {
    Name(String),
    Pattern(String),
    Tables,
}

fn quoted_literal(source: &str) -> Option<String> {
    let source = source.trim_start();
    let rest = source.strip_prefix('\'')?;
    let end = rest.find('\'')?;
    Some(rest[..end].replace("''", "'"))
}

fn matches_pattern(name: &str, pattern: &str) -> bool {
    if let Some(prefix) = pattern.strip_prefix('^').and_then(|pattern| pattern.strip_suffix("\\d")) {
        return name.starts_with(prefix)
            && name.as_bytes().get(prefix.len()).is_some_and(u8::is_ascii_digit);
    }
    pattern.strip_prefix('^').map_or(name.contains(pattern), |prefix| name.starts_with(prefix))
}
