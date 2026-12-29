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

//! pg_index.indkey stores attribute numbers. Zeroes consume expressions
//! from indexprs in order. Physical slots are assigned only when opening.
use super::*;
use query::{codec, Expr};
use crate::expression::{load_expressions, store_expressions};
use row_store::{KeyFormat, KeyOrder, KeyPart, RowCodec};

/// C, POSIX and the default collation use byte ordering, as does
/// text_pattern_ops. The catalog still distinguishes them for attachment.
#[derive(Clone, Copy, Default, PartialEq)]
pub struct ColumnKey {
    pub order: KeyOrder,
    pub collation: Option<Oid>,
    pub opclass: Option<Oid>,
}

/// An explicit inference constraint applies to a single index member.
/// Multiple occurrences of the same key can specify different constraints.
pub enum InferenceKey {
    Column(u64),
    Expression(Box<query::Expr>),
}

#[derive(Clone, PartialEq)]
pub enum IndexPart {
    Column(u64, ColumnKey),
    Included(u64),
    Expression(Box<IndexExpression>, ColumnKey),
}

/// Runtime properties are resolved when the expression is bound or loaded.
/// Only the query tree is serialized into pg_index.
#[derive(Clone, PartialEq)]
pub struct IndexExpression {
    pub(crate) label: Option<String>,
    pub(crate) value: Expr,
    record: Option<row_store::RecordKey>,
    pub(crate) name: std::borrow::Cow<'static, str>,
}

impl IndexExpression {
    // A duplicate-key report may reconstruct immutable built-in expressions,
    // but must never run user code a second time to generate an error detail.
    pub(crate) fn diagnostic_key(&self, reader: Reader<'_>, relation: Oid) -> Option<(String, Oid)> {
        fn user_call(expr: &Expr) -> bool {
            matches!(expr, Expr::Call { sql: Some(_), .. } | Expr::Call { function: query::Function::Sql { .. }, .. })
                || expr.any_child(user_call)
        }
        if user_call(&self.value) || self.value.exceeds_volatility(sql_types::postgres::routines::Volatility::Immutable) {
            return None;
        }
        let ty = self.value.try_return_type()?.builtin()?;
        let label = reader.resolver().index_expression_label(relation, &self.value, true).ok()?;
        Some((label, ty))
    }
}

impl IndexPart {
    pub(crate) fn expression(reader: Reader<'_>, relation: Oid, value: Expr, options: ColumnKey) -> Result<Self> {
        let ty = value.try_return_type().ok_or(Error::UnsupportedConstraint)?;
        let key = if let Some(element) = ty.record_element().filter(|_| ty.domain_array_storage().is_none()) {
            Some(reader.resolver().record_key(element)?.into_array())
        } else if ty.is_composite() {
            Some(reader.resolver().record_key(ty.oid())?)
        } else {
            None
        };
        let name = match &value {
            Expr::Call { function: query::Function::Sql { oid, .. }, .. } =>
                reader.require::<Proc>(*oid)?.proname.into(),
            Expr::Call { function: query::Function::Procedure(p), .. } if p.operator.is_none() =>
                reader.require::<Proc>(p.oid)?.proname.into(),
            Expr::Call { function: query::Function::Record, .. } => "row".into(),
            Expr::Call { function: query::Function::ArrayConstructor, .. } => "array".into(),
            _ => "expr".into(),
        };
        let label = matches!(ty.builtin(), Some(Oid::BOX | Oid::CIRCLE | Oid::INT4_RANGE))
            .then(|| reader.resolver().index_expression_label(relation, &value, true)).transpose()?;
        Ok(Self::Expression(Box::new(IndexExpression { value, record: key, name, label }), options))
    }

    pub(crate) fn options(&self) -> Option<&ColumnKey> {
        match self {
            Self::Column(_, key) | Self::Expression(_, key) => Some(key),
            Self::Included(_) => None,
        }
    }

    fn option(&self) -> Option<String> {
        let order = &self.options()?.order;
        Some((u8::from(order.descending) | (u8::from(order.nulls_first) << 1)).to_string())
    }
}

impl crate::IndexAccess {
    pub(crate) fn referenced_classes(self, parts: &[IndexPart]) -> std::collections::BTreeSet<Oid> {
        let mut classes = std::collections::BTreeSet::new();
        if let Self::GinTrigram(id) = self {
            classes.insert(id);
        } else if self == Self::Btree {
            for part in parts {
                if let Some(ColumnKey { opclass: Some(id), .. }) = part.options() {
                    if *id >= Oid(FIRST) { classes.insert(*id); }
                }
            }
        }
        classes
    }

    pub(crate) fn class_vector(self, reader: Reader<'_>, keys: &[Attribute], parts: &[IndexPart]) -> Result<String> {
        if self == Self::Btree && keys.iter().any(|a| a.atttypid == Oid::CIRCLE) {
            return Err(Error::NoOperatorClass("circle", "btree"));
        }
        if self == Self::Btree && parts.iter().any(|part| part.options().is_some_and(|k| k.opclass.is_some())) {
            let mut classes = Vec::with_capacity(keys.len());
            for (attr, part) in keys.iter().zip(parts) {
                if let Some(ColumnKey { opclass: Some(oid), .. }) = part.options() {
                    let class = reader.require::<OperatorClass>(*oid)?;
                    let record_image = *oid == crate::RECORD_IMAGE_OPS && attr.type_ref(reader)?.is_composite();
                    if class.opcmethod != self.oid() || !(record_image || class.accepts(attr.atttypid)) {
                        return Err(Error::UnsupportedConstraint);
                    }
                    classes.push(oid.0.to_string());
                } else {
                    classes.push(reader.index_classes(self.oid(), std::slice::from_ref(attr))?);
                }
            }
            return Ok(classes.join(" "));
        }
        let class = match self {
            Self::HashScalar(input) => OperatorClass::default_oid(self.oid(), input)
                .ok_or(Error::InvalidCatalog)?,
            Self::SpgistText if keys.len() != 1 || keys[0].atttypid != Oid::TEXT => {
                return Err(Error::UnsupportedConstraint);
            }
            Self::GistRange | Self::SpgistRange => {
                let [key] = keys else { return Err(Error::UnsupportedConstraint) };
                if !key.atttypid.is_range() && !(self == Self::GistRange && key.atttypid.is_multirange()) {
                    return Err(Error::UnsupportedConstraint);
                }
                return reader.index_classes(self.oid(), keys);
            }
            Self::GinIntArray => crate::opclass::ARRAY_OPS,
            Self::GinJsonb => crate::opclass::JSONB_OPS,
            Self::GinPath => crate::opclass::JSONB_PATH_OPS,
            Self::GinTrigram(id) => id,
            _ => return reader.index_classes(self.oid(), keys),
        };
        let key_type = if self == Self::GinJsonb { Oid::TEXT } else { Oid::INT4 };
        if keys.len() != 1 || keys[0].atttypid != key_type {
            return Err(Error::InvalidCatalog);
        }
        Ok(crate::records::argument_vector(&[class]))
    }
}

impl IndexEntry {
    pub(crate) fn collations(keys: &[Attribute]) -> String {
        crate::records::argument_vector(&keys.iter().map(|key| key.attcollation).collect::<Vec<_>>())
    }

    pub(crate) fn single_class(&self) -> Result<Oid> {
        Ok(Oid(self.indclass.parse().map_err(|_| Error::InvalidCatalog)?))
    }

    pub(crate) fn key_orders(&self) -> Result<Vec<KeyOrder>> {
        let orders = self.indoption.split_whitespace().map(|bits| {
            let flags = bits.parse::<u8>().map_err(|_| Error::InvalidCatalog)?;
            if flags > 3 { return Err(Error::InvalidCatalog); }
            Ok(KeyOrder { descending: flags & 1 != 0, nulls_first: flags & 2 != 0 })
        }).collect::<Result<Vec<_>>>()?;
        if orders.len() != usize::try_from(self.indnkeyatts)? {
            return Err(Error::InvalidCatalog);
        }
        Ok(orders)
    }
}

/// Compile a new or stored index against one physical row layout. The
/// predicate and all key expressions share column IDs, expansion and owner.
pub struct IndexCompiler<'a> {
    compiler: Option<RowExpressionCompiler>,
    codec: &'a RowCodec,
    owner: Option<&'a str>,
    virtuals: &'a query::VirtualColumns,
    ids: std::cell::OnceCell<Vec<u64>>,
}

impl<'a> IndexCompiler<'a> {
    pub(crate) fn new(
        compiler: Option<RowExpressionCompiler>,
        codec: &'a RowCodec,
        owner: Option<&'a str>,
        virtuals: &'a query::VirtualColumns,
    ) -> Self {
        Self { compiler, codec, owner, virtuals, ids: Default::default() }
    }

    fn ids(&self) -> &[u64] {
        self.ids.get_or_init(|| self.codec.columns().iter().map(|c| c.id).collect())
    }

    pub fn predicate(&self, predicate: Option<&Expr>) -> Result<Option<row_store::RowExpression>> {
        predicate.map(|expr| {
            let mut expanded = expr.clone();
            self.virtuals.expand_row(&mut expanded);
            self.compiler.ok_or(Error::UnsupportedConstraint)?(&expanded, self.ids())
                .map(|eval| eval.with_owner(self.owner))
        }).transpose()
    }

    pub fn parts(&self, parts: &[IndexPart]) -> Result<Vec<KeyPart>> {
        if parts.is_empty() {
            return Ok(Vec::new());
        }
        let ids = self.ids();
        parts
            .iter()
            .map(|part| match part {
                IndexPart::Included(id) if ids.contains(id) => Ok(KeyPart::Included(*id)),
                IndexPart::Included(_) => Err(Error::InvalidCatalog),
                IndexPart::Column(id, key) => {
                    let slot = ids.iter().position(|v| v == id).ok_or(Error::InvalidCatalog)?;
                    Ok(if key.opclass == Some(crate::RECORD_IMAGE_OPS) {
                        KeyPart::RecordImage(slot, key.order)
                    } else {
                        KeyPart::Column(slot, self.codec.column_format(slot, key.order).map_err(|_| Error::InvalidCatalog)?)
                    })
                }
                IndexPart::Expression(expr, options) => {
                    let mut expanded = expr.value.clone();
                    self.virtuals.expand_row(&mut expanded);
                    let physical = match &expanded {
                        Expr::Call { function: query::Function::Cast, return_type, operands, .. }
                            if return_type.is_domain() && operands.len() == 1
                                && operands[0].try_return_type() == Some(return_type.base_type()) => &operands[0],
                        value => value,
                    };
                    let eval = self.compiler.ok_or(Error::UnsupportedConstraint)?(physical, ids)?.with_owner(self.owner);
                    Ok(match &expr.record {
                        Some(key) => KeyPart::Record(eval, key.clone(), options.order),
                        None => {
                            let ty = expr.value.try_return_type().ok_or(Error::InvalidCatalog)?;
                            KeyPart::Expression(eval, KeyFormat::new(ty, options.order))
                        }
                    })
                }
            })
            .collect()
    }
}

#[derive(Default)]
pub(crate) struct StoredKeys {
    pub parts: Vec<IndexPart>,
    pub predicate: Option<Box<Expr>>,
    pub refs: codec::References,
}

impl IndexEntry {
    /// Only search keys select an operator class. For types without a
    /// registered PG class keep an invalid OID, never another type's class.
    pub(crate) fn btree_classes(types: impl IntoIterator<Item = Oid>) -> String {
        Self::classes(crate::opclass::BTREE, types)
    }

    pub(crate) fn classes(method: Oid, types: impl IntoIterator<Item = Oid>) -> String {
        let classes = types.into_iter().map(|ty| {
            let input = match ty {
                Oid::CSTRING => Oid::NAME,
                Oid::REGCLASS | Oid::REGPROC | Oid::REGPROCEDURE | Oid::REGOPERATOR | Oid::REGOPER | Oid::REGCOLLATION | Oid::REGDATABASE | Oid::REGDICTIONARY => Oid::OID,
                _ => ty,
            };
            OperatorClass::default_oid(method, input).unwrap_or(Oid::INVALID)
        }).collect::<Vec<_>>();
        crate::records::argument_vector(&classes)
    }


    /// A deferred primary constraint has an independent index tablet.
    /// Only a primary index sharing the base root is the row key.
    pub(crate) fn is_clustered_key(&self, class: &Class) -> bool {
        self.indisprimary != 0 && class.relkind == "i" && class.relfilenode.0 == 0
    }


    /// Only a primary key encoded in the row locator shares the heap tablet.
    pub(crate) fn is_tuple(&self) -> bool {
        self.indexprs.is_some() || self.indpred.is_some()
            || self.indkey.contains(' ')
            || self._column == 0 && self.indexrelid >= Oid(FIRST)
    }
}

impl Reader<'_> {
    pub(crate) fn index_classes(self, method: Oid, attrs: &[Attribute]) -> Result<String> {
        let types = attrs.iter().map(|a| {
            let oid = a.atttypid;
            if oid < Oid(FIRST) {
                return Ok(oid);
            }
            // A named type has its own OID but uses a polymorphic or base
            // operator class. Resolve stored and computed fields identically.
            let declared = a.type_ref(self)?;
            let ty = declared.base_type();
            Ok(if ty.is_named_enum() {
                Oid::ANYENUM
            } else if ty.is_composite() {
                Oid::RECORD
            } else if ty.record_element().is_some() || ty.enum_element().is_some() {
                Oid::ANYARRAY
            } else if ty.range_subtype().is_some() {
                Oid::ANY_RANGE
            } else {
                ty.oid()
            })
        }).collect::<Result<Vec<_>>>()?;
        Ok(IndexEntry::classes(method, types))
    }

    pub(crate) fn exclusion_operators(self, access: crate::IndexAccess, attrs: &[Attribute]) -> Result<String> {
        if let crate::IndexAccess::GistExclusion(ops) = access {
            if attrs.len() != ops.key_count() || attrs.iter().zip(ops.operators()).any(|(attr, op)| attr.atttypid != op.input_type()) {
                return Err(Error::UnsupportedConstraint);
            }
            return Ok(format!("{{{}}}", ops.operators().map(|op| op.oid().to_string()).collect::<Vec<_>>().join(",")));
        }
        let mut operators = Vec::with_capacity(attrs.len());
        for attr in attrs {
            let mut ty = sql_types::postgres::Oid::as_builtin(attr.atttypid)
                .ok_or(Error::UnsupportedConstraint)?;
            if ty == sql_types::postgres::Oid::VARCHAR {
                ty = sql_types::postgres::Oid::TEXT;
            }
            let op = self.resolver().binary_operator("=", ty)?.ok_or(Error::UnsupportedConstraint)?;
            operators.push(op.0.to_string());
        }
        Ok(format!("{{{}}}", operators.join(",")))
    }

    pub(crate) fn clustered_index(self, index: Oid) -> Result<bool> {
        let entry = self.require::<IndexEntry>(index)?;
        Ok(entry.is_clustered_key(&self.require::<Class>(index)?))
    }

    pub(crate) fn index_access(self, method: Oid, entry: &IndexEntry) -> Result<crate::IndexAccess> {
        if method == crate::opclass::GIST && entry.indisexclusion != 0 {
            use sql_types::postgres::{ExclusionOps, ExclusionOperator};
            let constraint = self.children::<Constraint>(Oid(2665), entry.indrelid)?.into_iter()
                .find(|c| c.contype == "x" && c.conindid == entry.indexrelid).ok_or(Error::InvalidCatalog)?;
            let codes = constraint.conexclop.as_deref().and_then(|s| s.strip_prefix('{')?.strip_suffix('}'))
                .ok_or(Error::InvalidCatalog)?;
            // The range overlap operator has one polymorphic OID. Restore
            // its physical bound representation from the index attribute.
            let attrs=self.attributes(entry.indexrelid)?;
            let operators = codes.split(',').enumerate().map(|(i,s)| {
                let op=ExclusionOperator::from_oid(Oid(s.parse().ok()?))?;
                Some(match (op,attrs.get(i)?.atttypid) {
                    (ExclusionOperator::Overlaps,Oid::TS_RANGE)=>ExclusionOperator::TimestampOverlap,
                    _=>op
                })
            })
                .collect::<Option<Vec<_>>>().ok_or(Error::InvalidCatalog)?;
            return Ok(crate::IndexAccess::GistExclusion(ExclusionOps::new(&operators).ok_or(Error::InvalidCatalog)?));
        }
        if method == crate::opclass::HASH {
            let class = self.require::<OperatorClass>(entry.single_class()?)?;
            return crate::IndexAccess::scalar_hash(class.opcintype).ok_or(Error::InvalidCatalog);
        }
        if matches!(method, crate::opclass::SPGIST | crate::opclass::GIST) {
            let class = self.require::<OperatorClass>(entry.single_class()?)?;
            if class.opcmethod != method {
                return Err(Error::InvalidCatalog);
            }
            return match (method, class.opcintype) {
                (crate::opclass::SPGIST, Oid::TEXT) if class.oid == crate::opclass::SPGIST_TEXT_OPS =>
                    Ok(crate::IndexAccess::SpgistText),
                (crate::opclass::SPGIST, Oid::ANY_RANGE) => Ok(crate::IndexAccess::SpgistRange),
                (crate::opclass::GIST, Oid::ANY_RANGE | Oid::ANY_MULTIRANGE) => Ok(crate::IndexAccess::GistRange),
                _ => Err(Error::InvalidCatalog),
            };
        }
        if method != crate::opclass::GIN {
            return (method == crate::opclass::BTREE).then_some(crate::IndexAccess::Btree).ok_or(Error::InvalidCatalog);
        }
        let class = self.require::<OperatorClass>(entry.single_class()?)?;
        if class.oid == crate::opclass::JSONB_PATH_OPS {
            Ok(crate::IndexAccess::GinPath)
        } else if class.oid == crate::opclass::JSONB_OPS {
            Ok(crate::IndexAccess::GinJsonb)
        } else if class.oid == crate::opclass::ARRAY_OPS && entry.indexprs.is_none() {
            Ok(crate::IndexAccess::GinIntArray)
        } else if class.is_trigram() {
            Ok(crate::IndexAccess::GinTrigram(class.oid))
        } else {
            Err(Error::InvalidCatalog)
        }
    }

    pub(crate) fn index_parts(self, entry: &IndexEntry) -> Result<StoredKeys> {
        if !entry.is_tuple() {
            return Ok(Default::default());
        }
        let rel = entry.indrelid;
        let (exprs, mut refs) = match &entry.indexprs {
            None => Default::default(),
            Some(data) => load_expressions(&self.resolver(), rel, data)?,
        };
        let mut exprs = exprs.into_iter();
        let mut parts = Vec::new();
        let key_count = usize::try_from(entry.indnkeyatts)?;
        if key_count == 0 || entry.indnkeyatts > entry.indnatts {
            return Err(Error::InvalidCatalog);
        }
        let orders = entry.key_orders()?;
        let mut collations = entry.indcollation.split_whitespace();
        let mut classes = entry.indclass.split_whitespace();
        for (slot, key) in entry.indkey.split(' ').enumerate() {
            let num = key.parse::<i16>().map_err(|_| Error::InvalidCatalog)?;
            let options = if slot < key_count {
                let parse = |s: Option<&str>| s.and_then(|v| v.parse().ok()).map(Oid).ok_or(Error::InvalidCatalog);
                Some((parse(collations.next())?, parse(classes.next())?))
            } else {
                None
            };
            if num == 0 {
                let value = exprs.next().ok_or(Error::InvalidCatalog)?;
                let (collation, class) = options.ok_or(Error::InvalidCatalog)?;
                let ty = value.try_return_type().ok_or(Error::InvalidCatalog)?;
                let options = ColumnKey {
                    order: *orders.get(slot).ok_or(Error::InvalidCatalog)?,
                    collation: (collation != ty.collation_oid()).then_some(collation),
                    opclass: (matches!(class, crate::TEXT_PATTERN_OPS | crate::RECORD_IMAGE_OPS) || class >= Oid(FIRST)).then_some(class),
                };
                parts.push(IndexPart::expression(self, entry.indrelid, value, options)?);
            } else {
                let attr = self.require::<Attribute>((i64::from(rel) << 16) | i64::from(num))?;
                if attr.attisdropped != 0 || num < 1 {
                    return Err(Error::InvalidCatalog);
                }
                refs.relations.entry(rel).or_default().insert(num);
                let id = attr._id.try_into()?;
                parts.push(if let Some((collation, class)) = options {
                    let collation = (collation != attr.attcollation).then_some(collation);
                    if let Some(oid) = collation {
                        self.resolver().with_collation(&attr.type_ref(self)?, oid)?;
                    }
                    IndexPart::Column(id, ColumnKey {
                        order: orders[slot],
                        collation,
                        opclass: (matches!(class, crate::TEXT_PATTERN_OPS | crate::RECORD_IMAGE_OPS) || class >= Oid(FIRST)).then_some(class),
                    })
                } else {
                    IndexPart::Included(id)
                });
            }
        }
        if exprs.next().is_some() || parts.len() != usize::try_from(entry.indnatts)? {
            return Err(Error::InvalidCatalog);
        }
        let predicate = if let Some(data) = &entry.indpred {
            let (mut values, dependencies) = load_expressions(&self.resolver(), rel, data)?;
            let predicate = values.pop().ok_or(Error::InvalidCatalog)?;
            if !values.is_empty() || predicate.sql_type() != Some(sql_types::postgres::Oid::BOOL.sql_type()) {
                return Err(Error::InvalidCatalog);
            }
            refs.merge(dependencies);
            Some(Box::new(predicate))
        } else {
            None
        };
        Ok(StoredKeys { parts, predicate, refs })
    }

    pub(crate) fn index_attributes(
        self,
        id: Oid,
        rel: Oid,
        parts: &[IndexPart],
    ) -> Result<Vec<Attribute>> {
        let method = self.require::<Class>(id)?.relam;
        let access = self.index_access(method, &self.require::<IndexEntry>(id)?)?;
        attributes(self, id, access, parts, &self.attributes(rel)?)
    }
}

impl Attribute {
    /// Index attributes carry the key type and column identity. Grants,
    /// defaults and generation expressions belong to the base column.
    pub(crate) fn into_index(mut self, index: Oid, number: usize) -> Result<Self> {
        self.set_inherited(false);
        self.attrelid = index;
        self.attnum = number.try_into()?;
        self._key = (i64::from(index) << 16) | self.attnum;
        self.atthasdef = 0;
        self.attnotnull = 0;
        self.attstattarget = None;
        self.attacl = None;
        self.attoptions = None;
        self.attfdwoptions = None;
        if let Some(key) = sql_types::postgres::Oid::as_builtin(self.atttypid)
            .and_then(|ty| crate::opclass::index_key_type(crate::opclass::BTREE, ty))
        {
            self.atttypid = key;
            self.attlen = key.len_bytes().into();
            self.attalign = key.alignment().into();
            self.attstorage = key.storage().into();
        }
        self.attidentity.clear();
        self.attgenerated.clear();
        Ok(self)
    }
}

pub(crate) fn distinct_index_field(names: &mut std::collections::BTreeSet<String>, base: &str) -> String {
    let mut name = base.to_owned();
    let mut suffix = 0;
    while !names.insert(name.clone()) {
        suffix += 1;
        let digits = suffix.to_string();
        let end = base.floor_char_boundary((63 - digits.len()).min(base.len()));
        name = format!("{}{digits}", &base[..end]);
    }
    name
}

fn attributes(reader: Reader<'_>, id: Oid, access: crate::IndexAccess, parts: &[IndexPart], columns: &[Attribute]) -> Result<Vec<Attribute>> {
    let method = access.oid();
    let mut names = std::collections::BTreeSet::new();
    parts
        .iter()
        .enumerate()
        .map(|(slot, part)| {
            let mut attr = match part {
                IndexPart::Column(column, _) | IndexPart::Included(column) => columns
                    .iter()
                    .find(|a| a._id as u64 == *column && a.attisdropped == 0)
                    .ok_or(Error::InvalidCatalog)?
                    .clone(),
                IndexPart::Expression(e, _) => {
                    let ty = e.value.sql_type().ok_or(Error::UnsupportedConstraint)?;
                    if ty.is_domain() {
                        Attribute::computed(id, slot, &e.name, ty.base_type().clone())?
                    } else if method == crate::opclass::HASH && ty.is_composite() {
                        Attribute::computed(id, slot, &e.name, Oid::INT4.sql_type())?
                    } else if e.record.is_some() {
                        let ty = if method == crate::opclass::GIN {
                            ty.record_element().and_then(sql_types::SqlType::composite)
                                .ok_or(Error::UnsupportedConstraint)?
                        } else {
                            ty
                        };
                        let mut attr = Attribute::view_column(id, slot, &e.name, ty)?;
                        attr.attalign = Oid::RECORD.alignment().into();
                        attr.attstorage = Oid::RECORD.storage().into();
                        attr
                    } else {
                        Attribute::computed(id, slot, &e.name, ty)?
                    }
                }
            };
            if let Some(ColumnKey { collation: Some(oid), .. }) = part.options() {
                if attr.attcollation == Oid::INVALID || method != crate::opclass::BTREE {
                    return Err(Error::UnsupportedConstraint);
                }
                attr.attcollation = *oid;
            }
            if method == crate::opclass::HASH && attr.atttypid != Oid::INT4 {
                let input = if attr.atttypid >= Oid(FIRST) && reader.resolver().is_enum(attr.atttypid)? {
                    Oid::ANYENUM
                } else {
                    attr.atttypid
                };
                crate::IndexAccess::scalar_hash(input).ok_or(Error::UnsupportedConstraint)?;
                // The operator class keeps the source type. The physical
                // index attribute is the 32-bit hash code.
                attr = Attribute::computed(id, slot, &attr.attname, Oid::INT4.sql_type())?;
            }
            if method == crate::opclass::GIN && attr.atttypid < Oid(FIRST) {
                let key = if access == crate::IndexAccess::GinJsonb && attr.atttypid == Oid::JSONB {
                    Oid::TEXT
                } else {
                    crate::opclass::index_key_type(method, attr.atttypid).ok_or(Error::UnsupportedConstraint)?
                };
                attr.atttypid = key;
                attr.attlen = key.len_bytes().into();
                attr.attalign = key.alignment().into();
                attr.attstorage = key.storage().into();
            }
            attr.attname = distinct_index_field(&mut names, &attr.attname);
            attr.into_index(id, slot + 1)
        })
        .collect()
}

#[derive(Clone, Copy)]
pub(crate) struct KeyConstraint {
    pub timing: crate::ConstraintTiming,
    pub oid: Oid,
    pub primary: bool,
    // A clustered leaf can be staged before its parent index exists.
    pub inherited: bool,
    pub parent: Oid,
}

impl Constraint {
    pub(crate) fn timing(&self) -> crate::ConstraintTiming {
        use crate::ConstraintTiming::*;
        if self.condeferred != 0 { Deferred } else if self.condeferrable != 0 { Deferrable } else { Immediate }
    }
}

pub(crate) struct TupleIndex<'a> {
    pub timing: crate::ConstraintTiming,
    pub access: crate::IndexAccess,
    pub exclusion: bool,
    pub valid: bool,
    pub constraint: Option<KeyConstraint>,
    pub id: Oid,
    pub name: &'a str,
    pub tablet: Option<storage_row::TabletId>,
    pub unique: bool,
    pub nulls_not_distinct: bool,
    pub parts: &'a [IndexPart],
    pub predicate: Option<&'a Expr>,
    pub parent: Option<Oid>,
}

impl Constraint {
    /// Each deferrable index has its own recheck trigger, including on
    /// partitions. The constraint tree supplies the SET CONSTRAINTS scope.
    pub(crate) fn index_trigger(&self, oid: Oid) -> Trigger {
        let prefix = if self.contype == "p" { "PK" } else { "Unique" };
        Trigger {
            oid,
            tgrelid: self.conrelid,
            tgparentid: Oid::INVALID,
            tgname: format!("{prefix}_ConstraintTrigger_{oid}"),
            tgfoid: Trigger::UNIQUE_RECHECK,
            tgtype: 1 | crate::TriggerEvent::Insert as i64 | crate::TriggerEvent::Update as i64,
            tgenabled: "O".into(),
            tgisinternal: 1,
            tgconstrrelid: Oid::INVALID,
            tgconstrindid: self.conindid,
            tgconstraint: self.oid,
            tgdeferrable: 1,
            tginitdeferred: self.condeferred,
            tgnargs: 0,
            tgattr: String::new(),
            tgargs: Vec::new(),
            tgqual: None,
            tgoldtable: None,
            tgnewtable: None,
        }
    }
}

impl Trigger {
    pub(crate) const UNIQUE_RECHECK: Oid = Oid(1250);
}

impl Writer<'_> {
    pub(crate) fn link_constraint(self, child: &Constraint) -> Result<()> {
        let owner = ObjectAddress::constraint(child.oid);
        self.record_dependency(owner, ObjectAddress::constraint(child.conparentid), DependencyKind::PartitionPrimary)?;
        self.record_dependency(owner, ObjectAddress::relation(child.conrelid), DependencyKind::PartitionSecondary)
    }

    pub(crate) fn insert_key_constraint(
        self,
        base: &Class,
        index: &Class,
        keys: &[i16],
        key_count: usize,
        key: KeyConstraint,
    ) -> Result<()> {
        self.insert_index_constraint(base, index, keys, key_count, key, None)
    }

    fn insert_index_constraint(
        self, base: &Class, index: &Class, keys: &[i16], key_count: usize, key: KeyConstraint,
        exclusion: Option<(String, &codec::References)>,
    ) -> Result<()> {
        let local = key.parent == Oid::INVALID;
        let numbers = keys.iter().take(key_count).map(i16::to_string).collect::<Vec<_>>();
        let constraint = Constraint {
            conislocal: local.into(),
            coninhcount: (!local).into(),
            convalidated: 1,
            conbin: None,
            oid: key.oid,
            conname: index.relname.clone(),
            connamespace: base.relnamespace,
            contype: if exclusion.is_some() { "x" } else if key.primary { "p" } else { "u" }.into(),
            contypid: Oid::INVALID, conexclop: exclusion.as_ref().map(|(ops, _)| ops.clone()),
            conrelid: base.oid,
            condeferrable: key.timing.flags().0,
            condeferred: key.timing.flags().1,
            conperiod: 0, conenforced: 1,
            conparentid: key.parent,
            confrelid: Oid::INVALID,
                confkey: None, confupdtype: String::new(), confdeltype: String::new(), confdelsetcols: None, confmatchtype: String::new(),
            conkey: format!("{{{}}}", numbers.join(",")),
            connoinherit: (!key.inherited).into(),
            conindid: index.oid,
        };
        self.insert(&constraint)?;
        if !local {
            self.link_constraint(&constraint)?;
        }
        let owner = ObjectAddress::constraint(key.oid);
        self.record_dependency(ObjectAddress::relation(index.oid), owner, DependencyKind::Internal)?;
        if constraint.condeferrable != 0 {
            let trigger = constraint.index_trigger(self.oid()?);
            self.insert(&trigger)?;
            self.record_dependency(ObjectAddress::whole(Trigger::DEF.oid, trigger.oid), owner, DependencyKind::Internal)?;
        }
        if let Some((_, refs)) = exclusion {
            for dep in DependencyEdge::references(owner, refs, Some(base.oid))? {
                self.record_dependency(dep.dependent, dep.referenced, dep.kind)?;
            }
            return Ok(());
        }
        for num in keys {
            self.record_dependency(owner, ObjectAddress::column(base.oid, (*num).into())?, DependencyKind::Auto)?;
        }
        Ok(())
    }

    pub(crate) fn link_index(self, class: &mut Class, rel: Oid, parent: Oid) -> Result<()> {
        let id = class.oid;
        class.relispartition = 1;
        // A recursive build can have created the parent in this statement.
        let current = self.tx.view()?;
        let reader = Reader { snapshot: current.as_ref(), ..self.read };
        let before = reader.require::<Class>(parent)?;
        if before.relhassubclass == 0 {
            let mut after = before.clone();
            after.relhassubclass = 1;
            self.change(Some(&before), Some(&after))?;
        }
        self.insert(&Inheritance::link(id, parent, 1))?;
        self.record_dependency(ObjectAddress::relation(id), ObjectAddress::relation(parent), DependencyKind::PartitionPrimary)?;
        self.record_dependency(ObjectAddress::relation(id), ObjectAddress::relation(rel), DependencyKind::PartitionSecondary)?;
        Ok(())
    }

    pub(crate) fn refresh_index_classes(self, entry: &IndexEntry, attrs: &[Attribute], parts: &[IndexPart]) -> Result<()> {
        let keys = attrs.get(..usize::try_from(entry.indnkeyatts)?).ok_or(Error::InvalidCatalog)?;
        let method = self.read.require::<Class>(entry.indexrelid)?.relam;
        let indclass = self.read.index_access(method, entry)?.class_vector(self.read, keys, parts)?;
        let indcollation = IndexEntry::collations(keys);
        if indclass != entry.indclass || indcollation != entry.indcollation {
            self.change(Some(entry), Some(&IndexEntry { indclass, indcollation, ..entry.clone() }))?;
        }
        Ok(())
    }

    pub(crate) fn refresh_index_attributes(
        self,
        entry: &IndexEntry,
        parts: &[IndexPart],
        schema: &VersionedColumns,
    ) -> Result<()> {
        let columns = schema
            .columns
            .iter()
            .filter(|c| c.definition.visible)
            .enumerate()
            .map(|(i, c)| Attribute::new(entry.indrelid, i + 1, c))
            .collect::<Result<Vec<_>>>()?;
        let old = self.read.attributes(entry.indexrelid)?;
        let method = self.read.require::<Class>(entry.indexrelid)?.relam;
        let access = self.read.index_access(method, entry)?;
        let mut next = attributes(self.read, entry.indexrelid, access, parts, &columns)?;
        if old.len() != next.len() {
            return Err(Error::InvalidCatalog);
        }
        if entry.indisexclusion != 0 {
            let key = self.read.children::<Constraint>(Oid(2665), entry.indrelid)?.into_iter()
                .find(|c| c.contype == "x" && c.conindid == entry.indexrelid)
                .ok_or(Error::InvalidCatalog)?;
            let ops = self.read.exclusion_operators(self.read.index_access(method, entry)?, next.get(..usize::try_from(entry.indnkeyatts)?).ok_or(Error::InvalidCatalog)?)?;
            if key.conexclop.as_ref() != Some(&ops) {
                let updated = Constraint { conexclop: Some(ops), ..key.clone() };
                self.change(Some(&key), Some(&updated))?;
            }
        }
        self.refresh_index_classes(entry, &next, parts)?;
        for (before, after) in old.iter().zip(&mut next) {
            after.attstattarget = before.attstattarget;
            if before != after {
                self.change(Some(before), Some(after))?;
            }
        }
        Ok(())
    }

    pub(crate) fn insert_tuple_index(self, base: &Class, index: &Index, name: &str) -> Result<codec::References> {
        self.write_tuple_index(base, TupleIndex {
            timing: index.timing,
            access: index.access,
            exclusion: index.exclusion,
            valid: index.ready,
            constraint: None,
            id: index.oid, name, tablet: Some(index.tablet), unique: index.unique,
            nulls_not_distinct: index.nulls_not_distinct,
            parts: &index.parts, predicate: index.predicate.as_deref(), parent: None,
        })
    }

    pub(crate) fn write_tuple_index(self, base: &Class, index: TupleIndex<'_>) -> Result<codec::References> {
        let TupleIndex { id, name, tablet, parent, .. } = index;
        let rel = base.oid;
        let columns = self.read.attributes(rel)?;
        let key_count = index.parts.iter().take_while(|p| !matches!(p, IndexPart::Included(_))).count();
        let mut exprs = Vec::new();
        let mut keys = Vec::new();
        for part in index.parts {
            match part {
                IndexPart::Column(column, _) | IndexPart::Included(column) => {
                    let a = columns
                        .iter()
                        .find(|a| a._id as u64 == *column && a.attisdropped == 0)
                        .ok_or(Error::InvalidCatalog)?;
                    keys.push(i16::try_from(a.attnum)?);
                }
                IndexPart::Expression(e, _) => {
                    exprs.push(e.value.clone());
                    keys.push(0);
                }
            }
        }
        let mut refs = codec::References::default();
        let resolver = self.read.resolver();
        let indexprs = store_expressions(&resolver, rel, exprs, &mut refs)?;
        let predicate = index.predicate.into_iter().cloned().collect();
        let indpred = store_expressions(&resolver, rel, predicate, &mut refs)?;
        refs.relations.entry(rel)
            .or_default()
            .extend(keys.iter().copied().filter(|&k| k != 0));
        let mut class = Class::relation(
            id,
            name,
            base.relnamespace,
            match tablet {
                Some(tablet) => self.read.db.local_tablet(tablet)?,
                None => LocalTabletId(0),
            },
            if tablet.is_some() { "i" } else { "I" },
            Oid::INVALID,
            keys.len(),
        );
        class.relam = index.access.oid();
        for opclass in index.access.referenced_classes(index.parts) {
            self.record_dependency(ObjectAddress::relation(id), ObjectAddress::opclass(opclass), DependencyKind::Normal)?;
        }
        class.relowner = base.relowner;
        class.relpersistence.clone_from(&base.relpersistence);
        if let Some(parent) = parent {
            self.link_index(&mut class, rel, parent)?;
        }
        self.insert(&class)?;
        let attrs = attributes(self.read, id, index.access, index.parts, &columns)?;
        for attr in &attrs {
            self.insert(attr)?;
        }
        self.insert(&IndexEntry {
            indexrelid: id,
            indrelid: rel,
            indisunique: (index.unique && !index.exclusion).into(),
            indisexclusion: index.exclusion.into(),
            indisprimary: index.constraint.is_some_and(|key| key.primary).into(),
            indisvalid: index.valid.into(),
            indisclustered: 0,
            indisreplident: 0,
            indisready: (index.valid || tablet.is_none()).into(),
            indislive: 1,
            indnatts: keys.len().try_into()?,
            indnkeyatts: key_count.try_into()?,
            indimmediate: (index.timing == crate::ConstraintTiming::Immediate).into(),
            indnullsnotdistinct: index.nulls_not_distinct.into(),
            indpred,
            indcollation: IndexEntry::collations(&attrs[..key_count]),
            indclass: index.access.class_vector(self.read, &attrs[..key_count], index.parts)?,
            indoption: index.parts.iter().filter_map(IndexPart::option).collect::<Vec<_>>().join(" "),
            indkey: keys
                .iter()
                .map(i16::to_string)
                .collect::<Vec<_>>()
                .join(" "),
            indexprs,
            _column: 0,
        })?;
        if index.exclusion {
            let key = match index.constraint {
                Some(key) => key,
                None => KeyConstraint { timing: index.timing, oid: self.oid()?, primary: false, inherited: false, parent: Oid::INVALID },
            };
            let operators = self.read.exclusion_operators(index.access, &attrs[..key_count])?;
            self.insert_index_constraint(base, &class, &keys, key_count, key, Some((operators, &refs)))?;
            return Ok(refs);
        }
        if let Some(key) = index.constraint {
            self.insert_key_constraint(base, &class, &keys, key_count, key)?;
            return Ok(refs);
        }
        for edge in
            DependencyEdge::references(ObjectAddress::relation(id), &refs, Some(rel))?
        {
            self.record_dependency(edge.dependent, edge.referenced, edge.kind)?;
        }
        Ok(refs)
    }
}
