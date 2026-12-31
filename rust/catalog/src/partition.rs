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

//! Boundaries are typed once at DDL time. The same comparison handles
//! overlap, validation of existing tuples, direct leaf writes and routing.
use super::*;
mod array_hash;
mod attributes;
mod conflict;
mod tree;
mod scan;
pub use scan::{ScanBranch, ScanBound};
mod join;
pub use join::JoinRestriction;
pub(crate) use tree::Dispatch;
pub use tree::{Equality, RestrictionKey};
mod keys;
mod record;
pub(crate) use record::RecordOrder;
pub(crate) use attributes::AttributeMap;
pub use conflict::Conflict;
pub(crate) use keys::KeyDefinition;
use values::ScalarValue;
use serde::{Deserialize, Serialize};

use std::cmp::Ordering;

#[derive(Clone)]
enum KeyOrder {
    Native,
    BlankPadded,
    Unsigned,
    Array(Oid),
    Int4Range,
    Record(RecordOrder),
    Enum(sql_types::SqlType),
    Sql(std::sync::Arc<row_store::RowExpression>),
}

impl KeyOrder {
    fn load(reader: Reader<'_>, class: &OperatorClass, input: Oid) -> Result<Self> {
        if class.oid >= Oid(crate::FIRST) {
            if IndexMethod::from_oid(class.opcmethod)? != IndexMethod::Btree {
                return Err(Error::UnsupportedConstraint);
            }
            let support = class.support(reader)?;
            if IndexMethod::native_integer_order(support.amproc) {
                return Ok(Self::Native);
            }
            let def = reader.resolver().load_function(reader.require::<Proc>(support.amproc)?)?;
            if def.args.iter().map(|t| t.builtin()).ne([Some(input); 2]) || def.result.oid() != Oid::INT4 || def.returns_set {
                return Err(Error::InvalidCatalog);
            }
            let query::FunctionBody::Expression(expr) = &def.body else {
                return Err(Error::UnsupportedConstraint);
            };
            // An earlier version compared bounds as the caller. Load such a
            // table so that it can be read and dropped, but never compare.
            let code = if def.standalone_body().is_some() {
                let code = reader.compiler.ok_or(Error::UnsupportedConstraint)?(expr, &[1, 2])?;
                crate::expression::apply_owner_rights(def.owner_rights.clone(), code)
            } else {
                let name = def.name.clone();
                row_store::RowExpression::new(name.capacity(), move |_, _, _, _, _| Err(Error::OwnerFunction(name.clone()).into()))
            };
            return Ok(Self::Sql(std::sync::Arc::new(code)));
        }
        if class.opcintype == Oid::ANY_RANGE && input == Oid::INT4_RANGE {
            return Ok(Self::Int4Range);
        }
        if class.opcintype == Oid::ANYARRAY {
            return Ok(Self::Array(input));
        }
        if input == Oid::BPCHAR {
            return Ok(Self::BlankPadded);
        }
        // Oid C, POSIX and the database default compare UTF-8 bytes.
        // oid_ops reads the same 32 bits as int4, but in unsigned order.
        Ok(if class.opcintype == Oid::OID { Self::Unsigned } else { Self::Native })
    }

    fn compare(&self, left: &Datum, right: &Datum) -> Result<Ordering> {
        Ok(match (self, left, right) {
            (Self::BlankPadded, Datum::Text(a), Datum::Text(b)) => unpad(a).cmp(unpad(b)),
            (Self::Record(order), Datum::Text(a), Datum::Text(b)) => order.compare(a, b)?,
            (Self::Enum(ty), Datum::Enum(a), Datum::Enum(b)) => {
                let members = ty.enum_members().ok_or(Error::InvalidCatalog)?;
                let rank = |member| members.rank(member).ok_or(Error::InvalidPartition);
                rank(*a)?.cmp(&rank(*b)?)
            }
            (Self::Int4Range, Datum::Text(a), Datum::Text(b)) => {
                let parse = |v: &[u8]| sql_types::postgres::Int4Range::from_bytes(v).ok_or(Error::InvalidCatalog);
                parse(a)?.cmp(&parse(b)?)
            }
            (Self::Array(ty), Datum::Text(a), Datum::Text(b)) => {
                values::array::compare(&ty.sql_type(), a, b).ok_or(Error::InvalidCatalog)?
            }
            (Self::Sql(program), Datum::Number(a), Datum::Number(b)) => {
                // Loading the table orders the stored bounds. Whoever adds a
                // bound or a row calls authorize first.
                let value = program.recompute(&[ScalarValue::bigint(*a), ScalarValue::bigint(*b)], None, None)
                    .map_err(Error::PartitionComparison)?;
                let Ok(Some(n)) = value.as_i64() else { return Err(Error::InvalidPartition) };
                n.cmp(&0)
            }
            (Self::Unsigned, Datum::Number(a), Datum::Number(b)) => (*a as u32).cmp(&(*b as u32)),
            (_, Datum::Float(a), Datum::Float(b)) =>
                f64::from_bits(*a as u64).total_cmp(&f64::from_bits(*b as u64)),
            (_, Datum::Numeric(a), Datum::Numeric(b)) => a.compare(b),
            (_, Datum::Number(a), Datum::Number(b)) => a.cmp(b),
            (_, Datum::Text(a), Datum::Text(b)) => a.cmp(b),
            (_, Datum::Min, Datum::Min) | (_, Datum::Max, Datum::Max)
            | (_, Datum::Null, Datum::Null) => Ordering::Equal,
            (_, Datum::Min, _) | (_, _, Datum::Max) => Ordering::Less,
            (_, Datum::Max, _) | (_, _, Datum::Min) => Ordering::Greater,
            (_, Datum::Null, _) => Ordering::Less,
            (_, _, Datum::Null) => Ordering::Greater,
            _ => return Err(Error::InvalidPartition),
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    Range,
    List,
    Hash,
}
pub struct Key {
    pub expression: query::Expr,
    pub class: Oid,
    pub collation: Oid,
}

/// The operator class uses a polymorphic input for named enums and records.
/// Bound coercion and pruning still need the concrete declaration.
pub fn key_input(ty: &sql_types::SqlType) -> Oid {
    if ty.is_named_enum() {
        Oid::ANYENUM
    } else {
        ty.base_type().builtin().unwrap_or(Oid::RECORD)
    }
}

impl Strategy {
    pub(crate) fn supports_key(self, input: Oid) -> bool {
        match input {
            Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::DATE | Oid::BOOL | Oid::TEXT
            | Oid::BPCHAR | Oid::VARCHAR | Oid::INT2_ARRAY | Oid::INT4_ARRAY
            | Oid::NUMERIC_ARRAY | Oid::FLOAT4_ARRAY | Oid::FLOAT8_ARRAY => true,
            Oid::INT8_ARRAY => self == Self::Hash,
            Oid::ANYENUM => self == Self::List,
            Oid::NUMERIC | Oid::FLOAT4 | Oid::FLOAT8 | Oid::TIMESTAMP | Oid::MONEY
            | Oid::RECORD | Oid::INT4_RANGE | Oid::OID_ARRAY | Oid::TEXT_ARRAY => {
                self != Self::Hash
            }
            _ => false,
        }
    }

    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Range => "r",
            Self::List => "l",
            Self::Hash => "h",
        }
    }
}

impl Partitioned {
    pub(crate) fn strategy(&self) -> Result<Strategy> {
        match self.partstrat.as_str() {
            "r" => Ok(Strategy::Range),
            "l" => Ok(Strategy::List),
            "h" => Ok(Strategy::Hash),
            _ => Err(Error::InvalidCatalog),
        }
    }
}

// SQL ordering is defined by the key's operator class. Structural
// equality alone cannot tell whether numeric bounds of different scales overlap.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Datum {
    Min,
    Null,
    /// The member OID survives label changes and sort position renumbering.
    Enum(Oid),
    Number(i64),
    /// Widened, canonical bits keep infinities and NaN lossless in JSON bounds.
    Float(i64),
    Numeric(#[serde(with = "numeric")] values::Decimal),
    Text(Vec<u8>),
    Max,
}

// Persist decimal text once at the catalog boundary. Route rows and
// compare bounds using exact coefficients, without reparsing or rounding.
mod numeric {
    use serde::{Deserialize, Deserializer, Serializer};
    use values::Decimal;

    pub(super) fn serialize<S: Serializer>(value: &Decimal, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&value.to_sql_text())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Decimal, D::Error> {
        let text = String::deserialize(d)?;
        Decimal::from_sql_text(text.as_bytes()).map_err(|_| serde::de::Error::custom("invalid numeric bound"))
    }
}

#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Bound {
    Range(Vec<Datum>, Vec<Datum>),
    List(Vec<Datum>),
    Hash { modulus: u32, remainder: u32 },
    Default,
}

pub(crate) fn float_text(bits: i64, ty: Oid) -> String {
    use sql_types::postgres::FloatText;
    let value = f64::from_bits(bits as u64);
    if ty == Oid::FLOAT4 { FloatText(value as f32).to_string() } else { FloatText(value).to_string() }
}

impl Bound {
    pub(crate) fn decode(class: &Class) -> Result<Self> {
        serde_json::from_str(class.relpartbound.as_deref().ok_or(Error::InvalidCatalog)?)
            .map_err(|_| Error::InvalidCatalog)
    }

    pub(crate) fn validate(
        &self,
        strategy: Strategy,
        types: &[Oid],
        members: Option<&sql_types::EnumMembers>,
    ) -> Result<()> {
        let valid = |d: &Datum, t: Oid| match d {
            Datum::Min | Datum::Max | Datum::Null => true,
            Datum::Enum(member) => t == Oid::ANYENUM
                && members.is_some_and(|values| values.rank(*member).is_some()),
            Datum::Float(_) => matches!(t, Oid::FLOAT4 | Oid::FLOAT8),
            Datum::Numeric(_) => t == Oid::NUMERIC,
            Datum::Number(n) => match t {
                Oid::BOOL => matches!(*n, 0 | 1),
                Oid::INT2 => i16::try_from(*n).is_ok(),
                Oid::INT4 | Oid::DATE => i32::try_from(*n).is_ok(),
                Oid::INT8 | Oid::MONEY | Oid::TIMESTAMP => true,
                _ => false,
            },
            Datum::Text(bytes) if t.category() == "A" => std::str::from_utf8(bytes).ok()
                .and_then(|s| sql_types::postgres::Array::parse(s, t)).is_some(),
            Datum::Text(bytes) if t == Oid::INT4_RANGE => sql_types::postgres::Int4Range::from_bytes(bytes).is_some(),
            Datum::Text(bytes) if t == Oid::RECORD => values::record::parse(bytes).is_ok(),
            Datum::Text(_) => matches!(t, Oid::VARCHAR | Oid::TEXT | Oid::BPCHAR),
        };
        let range = |v: &[Datum]| {
            v.len() == types.len()
                && v.iter()
                    .zip(types)
                    .all(|(d, t)| *d != Datum::Null && valid(d, *t))
                && v.windows(2)
                    .all(|w| !matches!(w[0], Datum::Min | Datum::Max) || w[0] == w[1])
        };
        let ok = match self {
            Self::Default => strategy != Strategy::Hash,
            Self::Range(a, b) => strategy == Strategy::Range && range(a) && range(b),
            Self::List(items) => {
                strategy == Strategy::List
                    && !items.is_empty()
                    && items
                        .iter()
                        .all(|d| !matches!(d, Datum::Min | Datum::Max) && valid(d, types[0]))
            }
            Self::Hash { modulus, remainder } => {
                strategy == Strategy::Hash && remainder < modulus && *modulus <= i32::MAX as u32
            }
        };
        ok.then_some(()).ok_or(Error::InvalidPartition)
    }

    fn contains(&self, map: &PartitionMap, key: &[Datum]) -> Result<bool> {
        Ok(match self {
            Self::Default => false,
            Self::List(items) => map.list_contains(items, &key[0])?,
            Self::Range(a, b) => {
                !key.contains(&Datum::Null)
                    && !map.compare(a, key)?.is_gt() && map.compare(key, b)?.is_lt()
            }
            Self::Hash { .. } => self.contains_hash(hash_key(key, &map.orders)?),
        })
    }

    fn contains_hash(&self, hash: u64) -> bool {
        matches!(self, Self::Hash { modulus, remainder }
            if hash % u64::from(*modulus) == u64::from(*remainder))
    }
}

const HASH_PARTITION_SEED: u64 = 0x7a5b22367996dcfd;

fn hash_bytes(bytes: &[u8]) -> u64 {
    sql_types::postgres::hash_bytes_extended(bytes, HASH_PARTITION_SEED)
}

// PostgreSQL folds int8 so equal int2, int4 and int8 values hash alike.
fn hash_integer(value: i64) -> u64 {
    let high = (value >> 32) as u32;
    let key = (value as u32) ^ if value >= 0 { high } else { !high };
    hash_bytes(&key.to_le_bytes())
}

// bpchar ignores only trailing ASCII spaces, including in hash support.
fn unpad(value: &[u8]) -> &[u8] {
    let end = value.iter().rposition(|&byte| byte != b' ').map_or(0, |i| i + 1);
    &value[..end]
}

fn hash_key(values: &[Datum], orders: &[KeyOrder]) -> Result<u64> {
    let mut hash = 0u64;
    for (value, order) in values.iter().zip(orders) {
        let part = match (order, value) {
            (_, Datum::Null | Datum::Min | Datum::Max) => continue,
            (_, Datum::Numeric(_) | Datum::Float(_) | Datum::Enum(_)) => return Err(Error::InvalidPartition),
            (_, Datum::Number(n)) => hash_integer(*n),
            (KeyOrder::BlankPadded, Datum::Text(value)) => hash_bytes(unpad(value)),
            (KeyOrder::Array(ty), Datum::Text(value)) => {
                array_hash::hash(*ty, value)?
            }
            (_, Datum::Text(value)) => hash_bytes(value),
        };
        hash ^= part
            .wrapping_add(0x49a0f4dd15e5a8e3)
            .wrapping_add(hash << 54)
            .wrapping_add(hash >> 7);
    }
    Ok(hash)
}

/// A bound query key in a single input relation's column namespace.
#[derive(Clone, Copy)]
pub enum PartitionJoinKey<'a> {
    Slot(usize),
    Expression(&'a query::Expr),
}

#[derive(Clone)]
pub struct PartitionMap {
    pub(crate) strategy: Strategy,
    // Includes every input column of expression keys for ALTER/DROP checks.
    pub(crate) slots: Vec<usize>,
    sources: Vec<keys::Source>,
    names: Vec<Option<String>>,
    relation_oid: Oid,
    relation: String,
    key_label: String,
    pub(crate) types: Vec<Oid>,
    collations: Vec<Oid>,
    orders: Vec<KeyOrder>,
    pub(crate) items: Vec<(Oid, Bound)>,
    pub(crate) default: Option<Oid>,
}

// Sort indices so a comparison failure leaves the catalog rows and routing
// entries untouched. Equal bounds retain their catalog scan order.
fn partition_order(
    count: usize,
    compare: impl Fn(usize, usize) -> Result<Ordering>,
) -> Result<Vec<usize>> {
    let mut error = None;
    let order = query::permutation::stable_order(count, &mut |a, b| {
        compare(a, b).unwrap_or_else(|err| {
            error = Some(err);
            Ordering::Equal
        })
    });
    error.map_or(Ok(order), Err)
}

impl PartitionMap {
    /// Ordered scans may concatenate children only for a plain range
    /// column with native ordering and no catch-all partition.
    pub(crate) fn ordered_slot(&self) -> Option<usize> {
        match (&self.strategy, self.sources.as_slice(), self.orders.as_slice(), self.default) {
            (Strategy::Range, [keys::Source::Slot(slot)], [KeyOrder::Native], None) => Some(*slot),
            _ => None,
        }
    }

    pub fn key_type(&self, i: usize) -> sql_types::SqlType {
        match &self.orders[i] {
            KeyOrder::Record(record) => record.ty.clone(),
            KeyOrder::Enum(ty) => ty.clone(),
            _ => self.types[i].sql_type(),
        }
    }

    pub fn hash_matches(&self, key: &[Datum], modulus: u32, remainder: u32) -> Result<bool> {
        if key.len() != self.orders.len() { return Err(Error::InvalidPartition); }
        let bound = Bound::Hash { modulus, remainder };
        bound.validate(self.strategy, &self.types, None)?;
        bound.contains(self, key)
    }

    pub fn types(&self) -> &[Oid] {
        &self.types
    }
    pub fn compare(&self, a: &[Datum], b: &[Datum]) -> Result<Ordering> {
        if a.len() != self.orders.len() || b.len() != self.orders.len() {
            return Err(Error::InvalidPartition);
        }
        for (order, (a,b)) in self.orders.iter().zip(a.iter().zip(b)) {
            let relation = order.compare(a,b)?;
            if !relation.is_eq() { return Ok(relation); }
        }
        Ok(Ordering::Equal)
    }

    /// LIST partitions appear at their least non-null datum. A partition
    /// accepting only NULL follows those with values, before DEFAULT.
    fn first_list_value(&self, bound: &Bound) -> Result<Option<usize>> {
        let Bound::List(items) = bound else { return Ok(None) };
        let mut first = None;
        for (i, value) in items.iter().enumerate() {
            if *value == Datum::Null { continue; }
            if let Some(previous) = first {
                if !self.orders[0].compare(value, &items[previous])?.is_lt() { continue; }
            }
            first = Some(i);
        }
        Ok(first)
    }

    fn compare_children(&self, (a, i): (&Bound, Option<usize>), (b, j): (&Bound, Option<usize>)) -> Result<Ordering> {
        Ok(match (a, b) {
            (Bound::Default, Bound::Default) => Ordering::Equal,
            (Bound::Default, _) => Ordering::Greater,
            (_, Bound::Default) => Ordering::Less,
            (Bound::Range(lo, _), Bound::Range(other, _)) => self.compare(lo, other)?,
            (Bound::List(x), Bound::List(y)) => match (i, j) {
                (Some(i), Some(j)) => self.orders[0].compare(&x[i], &y[j])?,
                _ => i.is_none().cmp(&j.is_none()),
            },
            (Bound::Hash { modulus: m, remainder: r }, Bound::Hash { modulus: n, remainder: s }) =>
                (m, r).cmp(&(n, s)),
            _ => return Err(Error::InvalidCatalog),
        })
    }

    /// Default partition constraints use the same B-tree ordering as routing.
    pub(crate) fn ordered_list_values(&self) -> Result<Vec<Datum>> {
        let mut values: Vec<&Datum> = Vec::new();
        for (_, bound) in &self.items {
            if let Bound::List(items) = bound {
                values.extend(items.iter());
            }
        }
        let order = partition_order(values.len(), |a, b| self.orders[0].compare(values[a], values[b]))?;
        Ok(order.into_iter().map(|i| values[i].clone()).collect())
    }

    pub fn list_contains(&self, items: &[Datum], key: &Datum) -> Result<bool> {
        for item in items {
            if self.orders[0].compare(item, key)?.is_eq() { return Ok(true); }
        }
        Ok(false)
    }

    /// Require the rights to place a new bound or row with the operator
    /// classes of this key.
    pub fn authorize(&self) -> Result<()> {
        self.orders.iter().try_for_each(|order| match order {
            KeyOrder::Sql(program) => program.authorize().map_err(Error::PartitionComparison),
            _ => Ok(()),
        })
    }

    pub fn validate(&self, bound: &Bound) -> Result<()> {
        let members = match self.orders.as_slice() {
            [KeyOrder::Enum(ty)] => ty.enum_members(),
            _ => None,
        };
        bound.validate(self.strategy, &self.types, members)?;
        if matches!(bound, Bound::Range(lo, hi) if !self.compare(lo, hi)?.is_lt()) {
            return Err(Error::InvalidPartition);
        }
        if let Some(conflict) = self.conflict(bound)? {
            return Err(Error::PartitionOverlap(conflict));
        }
        Ok(())
    }
    pub fn strategy(&self) -> Strategy {
        self.strategy
    }
    pub fn column_name(&self, i: usize) -> Option<&str> {
        self.names.get(i)?.as_deref()
    }

    fn key(&self, row: &[ScalarValue], stored: bool) -> error::Result<Vec<Datum>> {
        if !stored { self.authorize()?; }
        self.sources.iter().map(|source| source.eval(row, stored)).collect()
    }
    fn route_index(&self, key: &[Datum]) -> Result<Option<usize>> {
        Ok(self.matching_index(key)?.or_else(|| {
            self.default.and_then(|id| self.items.iter().position(|(oid, _)| *oid == id))
        }))
    }

    fn matching_index(&self, key: &[Datum]) -> Result<Option<usize>> {
        if self.strategy == Strategy::Hash && !self.items.is_empty() {
            // Every child uses the same hash even when the moduli differ.
            let hash = hash_key(key, &self.orders)?;
            return Ok(self.items.iter().position(|(_, bound)| bound.contains_hash(hash)));
        }
        for (index, (_, bound)) in self.items.iter().enumerate() {
            if bound.contains(self, key)? { return Ok(Some(index)); }
        }
        Ok(None)
    }

    pub fn route(&self, row: &[ScalarValue]) -> error::Result<Oid> {
        self.find_child(row, false)
    }
    pub(crate) fn find_child(&self, row: &[ScalarValue], stored: bool) -> error::Result<Oid> {
        let index = self.route_index(&self.key(row, stored)?)?.ok_or(Error::PartitionViolation)?;
        Ok(self.items[index].0)
    }
    pub fn accepts(&self, bound: &Bound, row: &[ScalarValue]) -> error::Result<bool> {
        let key = self.key(row, false)?;
        Ok(if matches!(bound, Bound::Default) {
            self.matching_index(&key)?.is_none()
        } else {
            bound.contains(self, &key)?
        })
    }
}

impl Reader<'_> {
    pub(crate) fn partition_map(
        self,
        class: &Class,
        schema: &VersionedColumns,
    ) -> Result<PartitionMap> {
        Ok(self.partition_children(class, schema, true)?.0)
    }

    fn partition_children(
        self,
        class: &Class,
        schema: &VersionedColumns,
        include_pending: bool,
    ) -> Result<(PartitionMap, Vec<Class>)> {
        let mut children = Vec::new();
        let mut first_values = Vec::new();
        let p = self.require::<Partitioned>(class.oid)?;
        let mut map = PartitionMap::load(self, class, &p, schema)?;
        for link in self.children::<Inheritance>(Oid(2187), class.oid)? {
            // A pending edge remains part of the constraint/dependency
            // graph until FINALIZE. New scans and writes omit that edge.
            if link.inhdetachpending != 0 && !include_pending { continue; }
            let c = self.require::<Class>(link.inhrelid)?;
            if c.relispartition != 1
                || !matches!(c.relkind.as_str(), "r" | "p")
                || link.inhseqno != 1
            {
                return Err(Error::InvalidCatalog);
            }
            let bound = Bound::decode(&c)?;
            map.validate(&bound).map_err(|_| Error::InvalidCatalog)?;
            if bound == Bound::Default {
                map.default = Some(c.oid);
            }
            let first = map.first_list_value(&bound)?;
            // Validation of later siblings must still see every prior bound.
            map.items.push((c.oid, bound));
            children.push(c);
            first_values.push(first);
        }
        if p.partdefid != map.default.unwrap_or(Oid::INVALID) {
            return Err(Error::InvalidCatalog);
        }
        // Routing indexes address the child array directly. Apply each
        // cycle to both arrays only after all comparisons succeeded.
        let order = partition_order(children.len(), |i, j| {
            map.compare_children(
                (&map.items[i].1, first_values[i]),
                (&map.items[j].1, first_values[j]),
            )
        })?;
        query::permutation::apply(order, |i, j| {
            children.swap(i, j);
            map.items.swap(i, j);
        });
        Ok((map, children))
    }
}
