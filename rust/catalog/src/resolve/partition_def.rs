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

//! Render the same typed bounds used for routing. Attribute numbers belong to
//! the parent, even when an attached table has a different physical layout.
use super::*;
use crate::partition::{key_input, Bound, Datum, Equality, KeyDefinition, PartitionJoinKey, Strategy};
use values::Temporal;

struct Key {
    date_style: DateStyle,
    wrap: bool,
    whole_row: bool,
    class: Option<String>,
    collation: Option<String>,
    input: Oid,
    operators: Vec<String>,
    pattern: bool,
    name: String,
    ty: sql_types::SqlType,
    type_name: String,
}

impl crate::partition::PartitionMap {
    pub fn bound_tuple(&self, values: &[Datum]) -> Result<String> {
        values
            .iter()
            .zip(0..self.types().len())
            .map(|(v, i)| literal(v, &self.key_type(i), None, DateStyle::Iso))
            .collect::<Result<Vec<_>>>()
            .map(|v| v.join(", "))
    }
}

fn tuple(values: &[Datum], keys: &[Key]) -> Result<String> {
    values
        .iter()
        .zip(keys)
        .map(|(v, k)| k.literal(v, false))
        .collect::<Result<Vec<_>>>()
        .map(|v| v.join(", "))
}

impl Resolver<'_, '_> {
    pub fn partition_name(self, oid: Oid) -> Result<String> {
        Ok(self.reader.require::<Class>(oid)?.relname)
    }

    fn partition_keys(self, table: &Partitioned) -> Result<Vec<Key>> {
        table
            .key_definitions(self.reader)?
            .into_iter()
            .map(|key| {
                let whole_row = matches!(&key.source, KeyDefinition::Expression(query::Expr::Call {
                    function: query::Function::WholeRow(..), ..
                }));
                let (name, ty, wrap) = match key.source {
                    KeyDefinition::Column(number) => {
                        let attr = self.reader.require::<Attribute>(
                            (i64::from(table.partrelid) << 16) | i64::from(number),
                        )?;
                        if attr.attisdropped != 0 {
                            return Err(Error::InvalidCatalog);
                        }
                        let ty = attr.type_ref(self.reader)?;
                        (identifier::quote(attr.attname), ty, false)
                    }
                    KeyDefinition::Expression(expr) => {
                        let ty = expr.sql_type().ok_or(Error::InvalidCatalog)?;
                        let wrap = match &expr {
                            query::Expr::Call {
                                function: query::Function::Procedure(p),
                                ..
                            } => p.operator.is_some(),
                            query::Expr::Call { function: query::Function::Sql { .. }, .. } => false,
                            _ => true,
                        };
                        let sql = self
                            .render_expressions(table.partrelid, &[expr])?
                            .pop()
                            .ok_or(Error::InvalidCatalog)?;
                        (sql, ty, wrap)
                    }
                };
                let builtin = key_input(&ty);
                let collation = if key.collation == ty.collation_oid() {
                    None
                } else {
                    Some(identifier::quote(self.reader.require::<Collation>(key.collation)?.collname))
                };
                let operators = if key.class.oid >= Oid(crate::FIRST) {
                    (1..=IndexMethod::from_oid(key.class.opcmethod)?.strategies() as i64).map(|i| {
                        let member = key.class.operator(self.reader, i)?;
                        Ok(self.reader.require::<Operator>(member.amopopr)?.oprname)
                    }).collect::<Result<Vec<_>>>()?
                } else {
                    Vec::new()
                };
                let class = if OperatorClass::default_oid(key.class.opcmethod, builtin) == Some(key.class.oid) {
                    None
                } else {
                    let visible = self.class_oid(key.class.opcmethod, TableName { schema: "", table: &key.class.opcname })?;
                    let name = identifier::quote(key.class.opcname);
                    if visible == Some(key.class.oid) {
                        Some(name)
                    } else {
                        let ns = self.reader.require::<Namespace>(key.class.opcnamespace)?;
                        Some(format!("{}.{name}", identifier::quote(ns.nspname)))
                    }
                };
                Ok(Key {
                    date_style: self.date_style(),
                    name,
                    wrap,
                    whole_row,
                    class,
                    collation,
                    input: match Oid::as_builtin(key.class.opcintype).ok_or(Error::InvalidCatalog)? {
                        Oid::ANYARRAY | Oid::ANY_RANGE => builtin,
                        input => input,
                    },
                    operators,
                    pattern: key.class.opcfamily == Oid(2095),
                    type_name: self.format_type(ty.oid(), Some(ty.typmod()))?,
                    ty,
                })
            })
            .collect()
    }

    pub fn hash_partition(self, oid: Oid) -> Result<Option<(String, Option<crate::partition::PartitionMap>)>> {
        let Some(class) = self.reader.get::<Class>(oid)? else { return Ok(None) };
        let map = if self.reader.get::<Partitioned>(oid)?.is_some_and(|p| p.partstrat == "h") {
            Some(self.reader.partition_map(&class, &self.reader.column_schema(&class)?)?)
        } else {
            None
        };
        Ok(Some((class.relname, map)))
    }

    /// Check order against the actual scan rather than assuming that a
    /// pruned or multi-level scan contains all immediate children.
    pub fn ordered_range_scan(self, oid: Oid, slot: usize, leaves: &[Oid]) -> Result<bool> {
        let class = self.reader.require::<Class>(oid)?;
        let schema = self.reader.column_schema(&class)?;
        let map = self.reader.partition_map(&class, &schema)?;
        Ok(map.ordered_slot() == Some(slot) && map.items.iter().map(|(id, _)| id).eq(leaves))
    }

    /// Inclusive integer intervals in the order used by this scan. An
    /// unbounded endpoint stops at the domain limit of the partition key.
    pub fn integer_leaf_ranges(self, table: &Relation, slot: usize) -> Result<Vec<(i64, i64)>> {
        let class = self.reader.require::<Class>(table.oid())?;
        let schema = self.reader.column_schema(&class)?;
        let map = self.reader.partition_map(&class, &schema)?;
        if map.ordered_slot() != Some(slot)
            || !map.items.iter().map(|(id, _)| *id).eq(table.leaves().iter().map(|leaf| leaf.oid()))
        {
            return Ok(Vec::new());
        }
        let (min, max) = match map.types[0] {
            Oid::INT2 => (i64::from(i16::MIN), i64::from(i16::MAX)),
            Oid::INT4 => (i64::from(i32::MIN), i64::from(i32::MAX)),
            Oid::INT8 => (i64::MIN, i64::MAX),
            _ => return Ok(Vec::new()),
        };
        let mut ranges = Vec::with_capacity(map.items.len());
        for (_, bound) in &map.items {
            let Bound::Range(lower, upper) = bound else { return Ok(Vec::new()) };
            let first = match lower.as_slice() {
                [Datum::Min] => min,
                [Datum::Number(n)] => *n,
                _ => return Ok(Vec::new()),
            };
            let last = match upper.as_slice() {
                [Datum::Max] => max,
                [Datum::Number(n)] if *n > first => *n - 1,
                _ => return Ok(Vec::new()),
            };
            ranges.push((first, last));
        }
        Ok(ranges)
    }

    /// Pair scans only if every key is routed to the same position on
    /// both sides. Matching leaf counts or creation order is insufficient.
    pub fn aligned_leaf_slots(
        self,
        sides: [(Oid, &[PartitionJoinKey<'_>], &[Oid]); 2],
        keys: std::ops::RangeInclusive<i64>,
    ) -> Result<Vec<usize>> {
        let [left, right] = sides;
        let layout = |(oid, key, leaves): (Oid, &[PartitionJoinKey<'_>], &[Oid])| -> Result<_> {
            let class = self.reader.require::<Class>(oid)?;
            let schema = self.reader.column_schema(&class)?;
            let map = self.reader.partition_map(&class, &schema)?;
            Ok((map.native_keys(key)
                && map.items.iter().map(|(id, _)| id).eq(leaves))
                .then_some(map))
        };
        let (Some(a), Some(b)) = (layout(left)?, layout(right)?) else {
            return Ok(Vec::new());
        };
        if a.strategy != b.strategy || a.types != b.types
            || !a.items.iter().map(|p| &p.1).eq(b.items.iter().map(|p| &p.1)) {
            return Ok(Vec::new());
        }
        // Identical routing maps include matching default partitions.
        // Only ordinary ranges support pruning by an integer interval.
        if keys == (i64::MIN..=i64::MAX) {
            return Ok((0..a.items.len()).collect());
        }
        if a.strategy != Strategy::Range || a.default.is_some() || a.types.len() != 1 {
            return Ok(Vec::new());
        }
        // The catalog range excludes its upper endpoint. The search range
        // includes both ends, including when an integer limit was saturated.
        let mut selected = Vec::new();
        for (i, (_, bound)) in a.items.iter().enumerate() {
            let Bound::Range(lower, upper) = bound else { return Ok(Vec::new()) };
            if !matches!(lower.as_slice(), [Datum::Number(n)] if n > keys.end())
                && !matches!(upper.as_slice(), [Datum::Number(n)] if n <= keys.start())
            {
                selected.push(i);
            }
        }
        Ok(selected)
    }

    pub fn scan_subtrees(self, table: &Relation, filters: &[Equality<'_>])
        -> Result<Option<Vec<usize>>> {
        self.reader.scan_subtrees(table, filters)
    }

    pub fn grouping_partitions(self, table: &Relation, keys: &[query::Expr]) -> Result<Vec<Vec<usize>>> {
        self.reader.grouping_partitions(table, keys)
    }

    pub fn join_subtrees(self, tables: [&Relation; 2], keys: &[[usize; 2]],
        filters: [&[Equality<'_>]; 2], choices: [&[crate::partition::JoinRestriction<'_>]; 2],
        bounds: Option<query::PartitionJoinBounds>) -> Result<Vec<[Vec<usize>; 2]>> {
        self.reader.join_subtrees(tables, keys, filters, choices, bounds)
    }

    pub fn partition_key(self, oid: Oid) -> Result<Option<String>> {
        let Some(table) = self.reader.get::<Partitioned>(oid)? else {
            return Ok(None);
        };
        let strategy = match table.strategy()? {
            Strategy::Range => "RANGE",
            Strategy::List => "LIST",
            Strategy::Hash => "HASH",
        };
        let keys = self.partition_keys(&table)?;
        let items = keys
            .into_iter()
            .map(|key| {
                let mut sql = if key.wrap { format!("({})", key.name) } else { key.name };
                if let Some(collation) = key.collation {
                    sql.push_str(&format!(" COLLATE {collation}"));
                }
                if let Some(class) = key.class {
                    sql.push_str(&format!(" {class}"));
                }
                sql
            })
            .collect::<Vec<_>>();
        Ok(Some(format!("{strategy} ({})", items.join(", "))))
    }

    fn partition_spec(self, class: &Class) -> Result<(Partitioned, Vec<Key>, Bound)> {
        let edge = self.reader.partition_link(class.oid)?;
        let table = self.reader.require::<Partitioned>(edge.inhparent)?;
        let mut keys = self.partition_keys(&table)?;
        for key in keys.iter_mut().filter(|k| k.whole_row) {
            key.name = format!("({}.*)::{}", identifier::quote(class.relname.clone()), key.type_name);
        }
        let bound = Bound::decode(class)?;
        let types: Vec<_> = keys.iter().map(|k| key_input(&k.ty)).collect();
        let members = keys.first().and_then(|key| key.ty.enum_members());
        bound
            .validate(table.strategy()?, &types, members)
            .map_err(|_| Error::InvalidCatalog)?;
        Ok((table, keys, bound))
    }

    pub(super) fn partition_bound(self, class: &Class) -> Result<String> {
        let (_, keys, bound) = self.partition_spec(class)?;
        Ok(match bound {
            Bound::Range(a, b) => format!(
                "FOR VALUES FROM ({}) TO ({})",
                tuple(&a, &keys)?,
                tuple(&b, &keys)?
            ),
            Bound::List(values) => {
                let items = values
                    .iter()
                    .map(|v| keys[0].literal(v, false))
                    .collect::<Result<Vec<_>>>()?;
                format!("FOR VALUES IN ({})", items.join(", "))
            }
            Bound::Hash { modulus, remainder } => {
                format!("FOR VALUES WITH (modulus {modulus}, remainder {remainder})")
            }
            Bound::Default => "DEFAULT".into(),
        })
    }

    pub fn partition_constraint(self, oid: Oid) -> Result<Option<String>> {
        let Some(class) = self.reader.get::<Class>(oid)? else {
            return Ok(None);
        };
        // An index partition inherits its parent index but has no tuple bound.
        if class.relispartition == 0 || matches!(class.relkind.as_str(), "i" | "I") {
            return Ok(None);
        }
        let mut terms = Vec::new();
        for ancestor in self.reader.partition_parents(&class)?.iter().rev() {
            if ancestor.relispartition != 0 {
                self.constraint_terms(ancestor, &mut terms)?;
            }
        }
        self.constraint_terms(&class, &mut terms)?;
        Ok((!terms.is_empty()).then(|| combine(terms, " AND ")))
    }

    fn constraint_terms(self, class: &Class, terms: &mut Vec<String>) -> Result<()> {
        let (table, keys, bound) = self.partition_spec(class)?;
        match bound {
            Bound::List(items) => terms.extend(keys[0].list_terms(&items)?),
            Bound::Range(lo, hi) => {
                terms.extend(not_null(&keys));
                terms.extend(range_terms(&keys, &lo, &hi)?);
            }
            Bound::Hash { modulus, remainder } => terms.push(format!(
                "satisfies_hash_partition('{}'::oid, {modulus}, {remainder}, {})",
                table.partrelid,
                names(&keys)
            )),
            Bound::Default => {
                let parent = self.reader.require::<Class>(table.partrelid)?;
                let schema = self.reader.column_schema(&parent)?;
                let map = self.reader.partition_map(&parent, &schema)?;
                if map.items.len() <= 1 {
                    return Ok(());
                }
                let excluded = match map.strategy {
                    Strategy::List => {
                        let values = map.ordered_list_values()?;
                        combine(keys[0].list_terms(&values)?, " AND ")
                    }
                    Strategy::Range => {
                        let mut terms = not_null(&keys);
                        let mut ranges = Vec::new();
                        for (_, bound) in map.items {
                            if let Bound::Range(lo, hi) = bound {
                                let mut parts = range_terms(&keys, &lo, &hi)?;
                                if parts.is_empty() {
                                    parts = not_null(&keys);
                                }
                                ranges.push(combine(parts, " AND "));
                            }
                        }
                        terms.push(combine(ranges, " OR "));
                        combine(terms, " AND ")
                    }
                    Strategy::Hash => return Err(Error::InvalidCatalog),
                };
                terms.push(format!("(NOT {excluded})"));
            }
        }
        Ok(())
    }
}

fn names(keys: &[Key]) -> String {
    keys.iter()
        .map(|k| k.name.as_str())
        .collect::<Vec<_>>()
        .join(", ")
}

fn not_null(keys: &[Key]) -> Vec<String> {
    keys.iter()
        .map(|k| format!("({} IS NOT NULL)", k.name))
        .collect()
}

fn combine(mut terms: Vec<String>, separator: &str) -> String {
    if terms.len() == 1 {
        terms.remove(0)
    } else {
        format!("({})", terms.join(separator))
    }
}

fn literal(value: &Datum, declaration: &sql_types::SqlType, cast: Option<&str>, style: DateStyle) -> Result<String> {
    let ty = key_input(declaration);
    let raw = match value {
        Datum::Null => return Ok("NULL".into()),
        Datum::Min => return Ok("MINVALUE".into()),
        Datum::Max => return Ok("MAXVALUE".into()),
        Datum::Enum(member) => declaration.enum_members()
            .and_then(|members| members.label(*member))
            .ok_or(Error::InvalidCatalog)?
            .replace('\'', "''"),
        Datum::Text(bytes) => std::str::from_utf8(bytes)
            .map_err(|_| Error::InvalidCatalog)?
            .replace('\'', "''"),
        Datum::Numeric(n) if !n.is_negative() && n.scale() > 0 => return Ok(n.to_sql_text()),
        Datum::Numeric(n) => n.to_sql_text(),
        Datum::Float(bits) => crate::partition::float_text(*bits, ty),
        Datum::Number(n) => match ty {
            Oid::BOOL => return Ok((*n != 0).to_string()),
            Oid::MONEY => sql_types::postgres::Money(*n).to_string(),
            Oid::INT4 if *n >= 0 => return Ok(n.to_string()),
            Oid::DATE => style.format(Temporal::Date(Some((*n).try_into()?))
                .iso_text()
                .ok_or(Error::InvalidCatalog)?),
            Oid::TIMESTAMP => sql_types::postgres::DateStyle::Iso.timestamp(*n, None)
                .ok_or(Error::InvalidCatalog)?,
            _ => n.to_string(),
        },
    };
    Ok(if let Some(name) = cast {
        format!("'{raw}'::{name}")
    } else {
        format!("'{raw}'")
    })
}

impl Key {
    fn literal(&self, value: &Datum, cast: bool) -> Result<String> {
        let mut text = literal(value, &self.ty, cast.then_some(&self.type_name), self.date_style)?;
        if cast {
            if let Some(collation) = &self.collation {
                text.push_str(&format!(" COLLATE {collation}"));
            }
        }
        Ok(text)
    }

    fn operand(&self) -> String {
        if key_input(&self.ty) != self.input || self.collation.is_some() {
            format!("({})::{}", self.name, self.input.display_name())
        } else {
            self.name.clone()
        }
    }

    fn list_terms(&self, items: &[Datum]) -> Result<Vec<String>> {
        let has_null = items.contains(&Datum::Null);
        let null_test = match (key_input(&self.ty) == Oid::RECORD, has_null) {
            (true, false) => "IS DISTINCT FROM NULL",
            (true, true) => "IS NOT DISTINCT FROM NULL",
            (false, false) => "IS NOT NULL",
            (false, true) => "IS NULL",
        };
        let mut terms = vec![format!("({} {null_test})", self.name)];
        let values = items
            .iter()
            .filter(|v| **v != Datum::Null)
            .map(|v| self.literal(v, true))
            .collect::<Result<Vec<_>>>()?;
        if key_input(&self.ty).category() == "A" && !values.is_empty() {
            // ANY over a multidimensional array would compare scalar elements.
            let comparisons = values.iter().map(|v| format!("({} = {v})", self.operand())).collect();
            terms.push(combine(comparisons, " OR "));
        } else if !values.is_empty() {
            let rhs = if values.len() == 1 {
                values.join("")
            } else {
                format!("ANY (ARRAY[{}])", values.join(", "))
            };
            terms.push(format!("({} = {rhs})", self.operand()));
        }
        Ok(if has_null {
            vec![combine(terms, " OR ")]
        } else {
            terms
        })
    }
}

// Expand lexicographic comparison, pulling out equal leading columns once.
fn range_terms(keys: &[Key], lo: &[Datum], hi: &[Datum]) -> Result<Vec<String>> {
    let mut terms = Vec::new();
    let common = lo.iter().zip(hi).take_while(|(a, b)| a == b).count();
    for (key, value) in keys.iter().zip(lo).take(common) {
        terms.push(format!(
            "({} = {})",
            key.operand(),
            key.literal(value, true)?
        ));
    }
    for (bound, lower) in [(lo, true), (hi, false)] {
        let mut choices = Vec::new();
        let mut prefix = Vec::new();
        for (i, (key, value)) in keys.iter().zip(bound).enumerate().skip(common) {
            if matches!(value, Datum::Min | Datum::Max) {
                break;
            }
            let strategy = match (lower, bound.get(i + 1)) {
                (true, None | Some(Datum::Min)) => 4,
                (true, _) => 5,
                (false, Some(Datum::Max)) => 2,
                (false, _) => 1,
            };
            let op = key.operators.get(strategy-1).map(String::as_str)
                .unwrap_or(["<", "<=", "=", ">=", ">"][strategy-1]);
            let lhs = key.operand();
            let rhs = key.literal(value, true)?;
            let mut branch = prefix.clone();
            if key.pattern {
                branch.push(format!("({lhs} ~{op}~ {rhs})"));
            } else {
                branch.push(format!("({lhs} {op} {rhs})"));
            }
            choices.push(combine(branch, " AND "));
            prefix.push(format!("({lhs} = {rhs})"));
        }
        if !choices.is_empty() {
            terms.push(combine(choices, " OR "));
        }
    }
    Ok(terms)
}
