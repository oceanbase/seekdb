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
use query::{codec, Expr};
use std::collections::BTreeSet;

impl CatalogEdit<'_> {
    /// A column referenced by a generation expression cannot be a TYPE
    /// target, even if a USING clause keeps the same physical encoding.
    pub fn check_generation_dependency(
        &self,
        table: ColumnTarget<'_>,
        name: &[u8],
        next: &catalog_types::native_table::VersionedColumns,
    ) -> Result<(), Error> {
        let schema = table.schema();
        if !schema
            .columns
            .iter()
            .any(|c| c.definition.generated && c.lifetime.contains(schema.generation))
        {
            return Ok(());
        }
        let Some(slot) = schema
            .columns
            .iter()
            .filter(|c| c.definition.visible)
            .position(|c| c.definition.name == name && c.lifetime.contains(schema.generation))
        else {
            return Ok(());
        };
        let address = ObjectAddress::column(table.oid(), (slot + 1).try_into()?)?;
        let read = self.writer().read;
        for dep in read.incoming(address)? {
            if dep.classid == DefaultExpr::DEF.oid && dep.deptype == "n" {
                let def = read.require::<DefaultExpr>(dep.objid)?;
                let column = read.require::<Attribute>((i64::from(def.adrelid) << 16) | def.adnum)?;
                if next.columns.iter().any(|c| c.definition.storage.id == column._id as u64
                    && c.lifetime.contains(next.generation)) {
                    return Err(Error::GeneratedDependency(
                        String::from_utf8_lossy(name).into_owned(), column.attname));
                }
            }
        }
        Ok(())
    }

    pub fn inherit_generated(&self, parent: &PartitionEdit, child: &crate::Relation, overrides: &[&[u8]]) -> Result<(), Error> {
        let source = parent.binding_relation(&parent.schema)?;
        let resolver = self.writer().read.resolver();
        let mut expressions = Vec::new();
        for column in &parent.schema.columns {
            let def = &column.definition;
            if !def.generated || !column.lifetime.contains(parent.schema.generation)
                || overrides.contains(&def.name.as_slice()) {
                continue;
            }
            let value = resolver.generation_expression(source.oid(), &def.storage.current_default)?;
            let value = crate::partition::AttributeMap::project_expression(&source, child, value, &resolver)?;
            let slot = child.codec().columns().iter().position(|c| c.name == def.name)
                .ok_or(Error::InvalidCatalog)?;
            expressions.push((slot, value));
        }
        self.stage_generated(child, expressions)?;
        Ok(())
    }

    /// Layout descriptors predate the replacement generation expressions.
    /// Recompile index programs from the final catalog before rebuilding them.
    pub fn rewrite_descriptor(&self, oid: Oid) -> Result<crate::Relation, Error> {
        let reader = self.writer().read;
        let class = reader.require::<Class>(oid)?;
        reader.open(&class)?.descriptor(Some(reader))
    }

    pub fn resolve_virtuals(
        &self,
        table: &mut crate::Relation,
    ) -> Result<Vec<(usize, row_store::RowExpression)>, Error> {
        table.resolve_virtuals(self.writer().read)
    }

    /// The target schema is already visible to this command. Encode variables
    /// as final attribute numbers, including gaps left by DROP COLUMN.
    pub fn stage_generated(
        &self,
        table: &crate::Relation,
        expressions: Vec<(usize, Expr)>,
    ) -> Result<Vec<(usize, row_store::RowExpression)>, Error> {
        let w = self.writer();
        let rel = table.oid();
        let attributes = w.read.attributes(rel)?;
        let columns = table.codec().columns();
        let ids: Vec<_> = columns.iter().map(|c| c.id).collect();
        let mut generated = BTreeSet::new();
        for &(slot, _) in &expressions {
            let column = columns.get(slot).ok_or(Error::InvalidCatalog)?;
            if !generated.insert(column.id) {
                return Err(Error::DuplicateColumn);
            }
        }
        let mut programs = Vec::with_capacity(expressions.len());
        for (slot, expr) in expressions {
            let target = attributes
                .iter()
                .find(|a| a.attisdropped == 0 && a._id as u64 == ids[slot])
                .ok_or(Error::MissingColumn)?;
            if target.atthasdef != 0 || (target._virtual != 0 && target._key_position != 0) {
                return Err(Error::UnsupportedConstraint);
            }
            if target._virtual != 0 {
                w.read.resolver().check_virtual_type(target.atttypid, target.attname.as_bytes())?;
                if expr.virtual_dependency().is_some() {
                    return Err(Error::UnsupportedConstraint);
                }
            }
            let program = w.read.compiler.ok_or(Error::UnsupportedConstraint)?(&crate::expression::specialize_tableoid(&expr, rel), &ids)?;
            let (bytes, refs) = codec::encode_expressions(rel, vec![expr], &w.read.resolver())
                .map_err(|_| Error::UnsupportedConstraint)?;
            let mut attr = target.clone();
            attr.attgenerated = if target._virtual != 0 { "v" } else { "s" }.into();
            attr.atthasdef = 1;
            w.change(Some(target), Some(&attr))?;
            let oid = w.oid()?;
            w.insert(&DefaultExpr {
                oid,
                adrelid: rel,
                adnum: attr.attnum,
                adbin: String::from_utf8(bytes).map_err(|_| Error::InvalidCatalog)?,
            })?;
            let address = ObjectAddress::default_expr(oid);
            w.record_dependency(
                address,
                ObjectAddress::column(rel, attr.attnum)?,
                DependencyKind::Internal,
            )?;
            let mut refs = refs;
            let local = refs.relations.remove(&rel).ok_or(Error::InvalidCatalog)?;
            self.lock_references(&refs)?;
            for edge in crate::DependencyEdge::references(address, &refs, None)? {
                w.record_dependency(edge.dependent, edge.referenced, edge.kind)?;
            }
            for num in local {
                let source = attributes
                    .get(usize::try_from(num - 1)?)
                    .ok_or(Error::InvalidCatalog)?;
                if !source.attgenerated.is_empty() || generated.contains(&(source._id as u64)) {
                    return Err(Error::GeneratedReference(source.attname.clone()));
                }
                w.record_dependency(
                    address,
                    ObjectAddress::column(rel, num.into())?,
                    DependencyKind::Normal,
                )?;
            }
            if target._virtual == 0 {
                programs.push((slot, program));
            }
        }
        Ok(programs)
    }
}
