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

//! Attribute numbers and expression trees are durable. Only the open
//! descriptor owns physical input slots and compiled programs.
use super::*;
use std::sync::{Arc, OnceLock};

pub(crate) enum KeyDefinition {
    Column(u16),
    Expression(query::Expr),
}

pub(crate) struct StoredKey {
    pub source: KeyDefinition,
    pub class: OperatorClass,
    pub collation: Oid,
}

impl Partitioned {
    pub(crate) fn key_definitions(&self, reader: Reader<'_>) -> Result<Vec<StoredKey>> {
        let mut expressions = match &self.partexprs {
            Some(node) => crate::expression::load_expressions(
                &reader.resolver(), self.partrelid, node,
            )?.0.into_iter(),
            None => Vec::new().into_iter(),
        };
        let mut keys = Vec::new();
        let mut classes = self.partclass.split_ascii_whitespace();
        let mut collations = self.partcollation.split_ascii_whitespace();
        let parse_oid = |s: Option<&str>| {
            s.and_then(|s| s.parse().ok())
                .map(Oid)
                .ok_or(Error::InvalidCatalog)
        };
        for number in self.partattrs.split_ascii_whitespace() {
            let number = number.parse::<u16>().map_err(|_| Error::InvalidCatalog)?;
            let source = if number == 0 {
                KeyDefinition::Expression(expressions.next().ok_or(Error::InvalidCatalog)?)
            } else {
                KeyDefinition::Column(number)
            };
            let class = reader.require::<OperatorClass>(parse_oid(classes.next())?)?;
            if class.opcmethod != self.strategy()?.index_method().oid() {
                return Err(Error::InvalidCatalog);
            }
            let collation = parse_oid(collations.next())?;
            if collation != Oid::INVALID {
                reader.require::<Collation>(collation)?;
            }
            keys.push(StoredKey {
                source,
                class,
                collation,
            });
        }
        if keys.is_empty()
            || keys.len() != usize::try_from(self.partnatts)?
            || expressions.next().is_some()
            || classes.next().is_some()
            || collations.next().is_some()
        {
            return Err(Error::InvalidCatalog);
        }
        Ok(keys)
    }
}

#[derive(Clone)]
pub(super) enum Source {
    Slot(usize),
    Computed(Arc<Program>),
}

pub(super) struct Program {
    compiler: RowExpressionCompiler,
    inputs: Arc<[u64]>,
    expression: query::Expr,
    code: OnceLock<row_store::RowExpression>,
}

impl Source {
    fn computed(
        compiler: RowExpressionCompiler,
        inputs: Arc<[u64]>,
        expression: query::Expr,
    ) -> Self {
        Self::Computed(Arc::new(Program {
            compiler,
            inputs,
            expression,
            code: OnceLock::new(),
        }))
    }

    pub(super) fn remap(&mut self, to_leaf: &[usize], to_parent: &[usize]) -> Result<()> {
        match self {
            Self::Slot(i) => *i = *to_leaf.get(*i).ok_or(Error::InvalidCatalog)?,
            Self::Computed(p) => {
                let inputs = to_parent
                    .iter()
                    .map(|i| p.inputs.get(*i).copied().ok_or(Error::InvalidCatalog))
                    .collect::<Result<Vec<_>>>()?;
                *self = Self::computed(p.compiler, inputs.into(), p.expression.clone());
            }
        }
        Ok(())
    }

    pub(super) fn matches(&self, expression: &query::Expr, codec: &row_store::RowCodec) -> bool {
        match self {
            Self::Computed(p) => &p.expression == expression,
            Self::Slot(i) => matches!(expression, query::Expr::Column(query::ColumnRef::Column(var))
                if var.catalog_id() == Some(query::CatalogColumnId(codec.columns()[*i].id))),
        }
    }

    pub(super) fn eval(&self, row: &[ScalarValue], stored: bool) -> error::Result<Datum> {
        match self {
            Self::Slot(i) => Ok(Datum::from_value(
                row.get(*i).ok_or(Error::InvalidCatalog)?,
            )?),
            Self::Computed(p) => {
                // DDL needs the bound key and its dependencies without executing
                // a procedural function. Compile only when routing the first row.
                let code = match p.code.get() {
                    Some(code) => code,
                    None => {
                        let compiled = (p.compiler)(&p.expression, &p.inputs)?;
                        p.code.get_or_init(|| compiled)
                    }
                };
                let value = if stored { code.recompute(row, None, None) } else { code.evaluate(row) }?;
                Ok(Datum::from_value(&value)?)
            }
        }
    }
}

impl Datum {
    pub fn from_value(value: &ScalarValue) -> Result<Self> {
        if value.is_null() {
            return Ok(Self::Null);
        }
        if let Some(member) = value.enum_member() {
            return Ok(Self::Enum(member));
        }
        if let Ok(Some(n)) = value.as_i64() {
            return Ok(Self::Number(n));
        }
        if let Ok(Some(float)) = value.as_float() {
            return Ok(Self::Float(values::float_key(float)));
        }
        if let Ok(Some(bytes)) = value.as_bytes() {
            return Ok(Self::Text(bytes.to_vec()));
        }
        if let Ok(Some(decimal)) = value.as_decimal() {
            return Ok(Self::Numeric(decimal.clone()));
        }
        Err(Error::InvalidPartition)
    }
}

impl PartitionMap {
    pub(crate) fn native_keys(&self, keys: &[super::PartitionJoinKey<'_>]) -> bool {
        use super::{KeyOrder, PartitionJoinKey};
        !keys.is_empty()
            && self.sources.len() == keys.len()
            && self.orders.iter().all(|order| matches!(order, KeyOrder::Native))
            && self.sources.iter().zip(keys).all(|(source, key)| match (source, key) {
                (Source::Slot(i), PartitionJoinKey::Slot(j)) => i == j,
                (Source::Computed(program), PartitionJoinKey::Expression(expr)) => &program.expression == *expr,
                _ => false,
            })
    }

    pub(super) fn load(
        reader: Reader<'_>,
        class: &Class,
        p: &Partitioned,
        schema: &VersionedColumns,
    ) -> Result<Self> {
        let mut slots = Vec::new();
        let mut expression_slots = std::collections::BTreeSet::new();
        let mut types = Vec::new();
        let mut collations = Vec::new();
        let mut orders = Vec::new();
        let mut sources = Vec::new();
        let mut names = Vec::new();
        let mut labels = Vec::new();
        let mut renderer = None;
        let mut inputs = None::<Arc<[u64]>>;
        let strategy = p.strategy()?;
        let live = schema
            .columns
            .iter()
            .filter(|c| c.lifetime.contains(schema.generation));
        for key in p.key_definitions(reader)? {
            let (source, ty, name) = match key.source {
                KeyDefinition::Column(number) => {
                    // Dropped attributes retain an attnum but do not occupy a slot.
                    let (offset, column) = schema
                        .columns
                        .iter()
                        .enumerate()
                        .filter(|(_, c)| c.definition.visible)
                        .nth(usize::from(number) - 1)
                        .filter(|(_, c)| c.lifetime.contains(schema.generation))
                        .ok_or(Error::InvalidCatalog)?;
                    let ty = column
                        .definition
                        .sql_type.clone()
                        .ok_or(Error::InvalidCatalog)?;
                    let name = String::from_utf8(column.definition.name.clone())
                        .map_err(|_| Error::InvalidCatalog)?;
                    let slot = schema.columns[..offset]
                        .iter()
                        .filter(|c| c.lifetime.contains(schema.generation))
                        .count();
                    labels.push(sql_types::postgres::identifier::quote(name.clone()));
                    slots.push(slot);
                    (Source::Slot(slot), ty, Some(name))
                }
                KeyDefinition::Expression(expr) => {
                    let ty = expr.sql_type().ok_or(Error::InvalidCatalog)?;
                    if renderer.is_none() {
                        renderer = Some(reader.resolver().schema_renderer(schema, |bytes| {
                            let ident =
                                std::str::from_utf8(bytes).map_err(|_| Error::InvalidCatalog)?;
                            Ok(sql_types::postgres::identifier::quote(ident.to_owned()))
                        })?);
                    }
                    labels.push(renderer.as_mut().ok_or(Error::InvalidCatalog)?(&expr)?);
                    let ids = inputs.get_or_insert_with(|| {
                        live.clone().map(|c| c.definition.storage.id).collect()
                    });
                    for (slot, id) in ids.iter().enumerate() {
                        if !matches!(expr, query::Expr::Call { function: query::Function::WholeRow(..), .. })
                            && expr.references_column(query::CatalogColumnId(*id)) {
                            expression_slots.insert(slot);
                        }
                    }
                    (
                        Source::computed(
                            reader.compiler.ok_or(Error::UnsupportedConstraint)?,
                            ids.clone(),
                            expr,
                        ),
                        ty,
                        None,
                    )
                }
            };
            let builtin = key_input(&ty);
            if !strategy.supports_key(builtin)
                || !key.class.accepts(builtin)
                || (ty.collation_oid() == Oid::INVALID) != (key.collation == Oid::INVALID)
            {
                return Err(Error::InvalidCatalog);
            }
            types.push(builtin);
            collations.push(key.collation);
            orders.push(match builtin {
                Oid::RECORD => KeyOrder::Record(RecordOrder::load(reader, ty.oid())?),
                Oid::ANYENUM if ty.is_named_enum() => KeyOrder::Enum(ty),
                Oid::ANYENUM => return Err(Error::InvalidCatalog),
                _ => KeyOrder::load(reader, &key.class, builtin)?,
            });
            sources.push(source);
            names.push(name);
        }
        slots.extend(expression_slots);
        slots.sort_unstable();
        Ok(Self {
            relation_oid: class.oid,
            relation: class.relname.clone(),
            key_label: labels.join(", "),
            strategy,
            slots,
            types,
            collations,
            orders,
            names,
            sources,
            items: Vec::new(),
            default: None,
        })
    }
}
