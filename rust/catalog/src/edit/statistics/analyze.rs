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

//! A table has one sample, regardless of how many statistics objects it owns.
//! The samples and reltuples are published by the same maintenance statement.
use super::sample::Dimension;
use super::*;
use std::hash::{BuildHasher, RandomState};
use values::ScalarValue;

pub struct StatisticsSample {
    relation: crate::Relation,
    attributes: Vec<Attribute>,
    definitions: Vec<(Statistics, usize)>,
    indexes: Vec<Oid>,
    capacity: usize,
    random: RandomState,
    count: u64,
    rows: Vec<Vec<ScalarValue>>,
}

impl StatisticsSample {
    pub fn relation(&self) -> &crate::Relation {
        &self.relation
    }

    /// Build the physical-to-logical attribute mapping once per leaf.
    pub fn leaf_mapping(&self, leaf: &crate::Relation) -> Result<crate::Relation, Error> {
        leaf.clone().under_parent(self.relation.codec())
    }

    pub fn observe(&mut self, row: &[ScalarValue]) {
        self.count += 1;
        // Keep at least one tuple. If a wide row lowers the budget, thin the
        // existing reservoir uniformly before considering the incoming row.
        const SAMPLE_BYTES: usize = 32 * 1024 * 1024;
        let width = std::mem::size_of_val(row)
            + row
                .iter()
                .map(ScalarValue::retained_payload_bytes)
                .sum::<usize>();
        self.capacity = self.capacity.min((SAMPLE_BYTES / width.max(1)).max(1));
        while self.rows.len() > self.capacity {
            let n = self.rows.len();
            let index = self.random.hash_one((self.count, n)) as usize % n;
            self.rows.swap_remove(index);
        }
        // Reservoir sampling gives late rows the same chance as early rows.
        if self.rows.len() < self.capacity {
            self.rows.push(row.to_vec());
        } else {
            let slot = self.random.hash_one(self.count) % self.count;
            if slot < self.capacity as u64 {
                self.rows[slot as usize].clone_from_slice(row);
            }
        }
    }
}

impl CatalogEdit<'_> {
    pub(in crate::edit) fn statistics_sample(
        &self,
        edit: &MaintenanceTarget,
        columns: &[&str],
        default_target: i64,
    ) -> Result<Option<StatisticsSample>, Error> {
        let read = self.writer().read;
        let mut definitions = Vec::new();
        let mut target = 0;
        for row in read.children::<Statistics>(Oid(3379), edit.class.oid)? {
            if row.stxstattarget == Some(0) {
                continue;
            }
            if !columns.is_empty() {
                let mut complete = true;
                for key in row.keys()? {
                    let attr = read.statistics_column(row.stxrelid, key)?;
                    complete &= columns.contains(&attr.attname.as_str());
                }
                if !complete {
                    continue;
                }
            }
            self.lock_statistics(row.oid)?;
            let effective = row.stxstattarget.unwrap_or(default_target) as usize;
            target = target.max(effective);
            definitions.push((row, effective));
        }
        let mut indexes = Vec::new();
        if columns.is_empty() {
            for index in edit.heap.iter().flat_map(|table| &table.indexes) {
                if index.valid && (index.predicate.is_some()
                    || index.parts.iter().any(|p| matches!(p, crate::IndexPart::Expression(..))))
                {
                    indexes.push(index.oid);
                    target = target.max(100);
                }
            }
        }
        let attributes: Vec<_> = read.attributes(edit.class.oid)?.into_iter()
            .filter(|a| a.attisdropped == 0 && a._virtual == 0 && a.attstattarget != Some(0))
            .filter(|a| columns.is_empty() || columns.contains(&a.attname.as_str()))
            .filter(|a| matches!(a.atttypid, Oid::INT2 | Oid::INT4 | Oid::INT8 | Oid::FLOAT4
                | Oid::FLOAT8 | Oid::TEXT | Oid::NAME | Oid::VARCHAR | Oid::BOOL | Oid::NUMERIC))
            .collect();
        for attr in &attributes {
            target = target.max(attr.attstattarget.unwrap_or(default_target) as usize);
        }
        if edit.parent.is_none() && definitions.is_empty() && indexes.is_empty() && attributes.is_empty() {
            return Ok(None);
        }
        let relation = if edit.class.relkind == "p" {
            read.open_partition_scan(&edit.class, read.column_schema(&edit.class)?, true, &[], Default::default(), None)?
        } else {
            read.cached_relation(&edit.class, || read.open(&edit.class))?
        };
        let capacity = 300 * target.max(default_target.max(1) as usize);
        Ok(Some(StatisticsSample {
            relation,
            attributes,
            definitions,
            indexes,
            capacity,
            random: RandomState::new(),
            count: 0,
            rows: Vec::new(),
        }))
    }

    pub fn publish_statistics(
        &self,
        edit: &mut MaintenanceTarget,
        sample: StatisticsSample,
        notice: Option<&dyn Fn(String)>,
        calls: Option<&row_store::RowCall<'_>>,
    ) -> error::Result<()> {
        let w = self.writer();
        // Use the same predicate and key projection as the index build.
        // For partial indexes estimate the population from matching tuples.
        for id in &sample.indexes {
            let target = sample.relation.index_target(*id)?;
            let codec = sample.relation.codec();
            let mut matches = 0u64;
            for row in &sample.rows {
                let primary = row_store::row_key(codec, row)?;
                let entries = target.entries_with_calls(codec, &primary, row, notice, calls)?;
                matches += u64::from(!entries.is_empty());
            }
            let old = w.read.require::<Class>(*id)?;
            let mut new = old.clone();
            new.reltuples = (sample.count as f32 * matches as f32 / sample.rows.len().max(1) as f32).into();
            if new != old {
                w.change(Some(&old), Some(&new))?;
                w.invalidate_relation(*id)?;
            }
        }
        if sample.rows.is_empty() {
            edit.ranges = Some(Vec::new());
            return Ok(());
        }
        let columns = sample.relation.codec().columns();
        let mut changed = None;
        for attr in &sample.attributes {
            let slot = columns.iter().position(|col| col.id == attr._id as u64)
                .ok_or(Error::InvalidCatalog)?;
            let mut dim = Dimension::new(attr.attnum as i16, columns[slot].column_type.sql_type.clone());
            for row in &sample.rows {
                dim.push(&row[slot])?;
            }
            let mut data = dim.column_stats(w.read, attr, sample.count, &sample.rows, slot)?;
            let inherited = sample.relation.is_partitioned();
            data.stainherit = inherited.into();
            let key = if inherited { "n_distinct_inherited=" } else { "n_distinct=" };
            if let Some(value) = attr.attoptions.as_deref().and_then(|options| {
                options.trim_matches(['{', '}']).split(',').find_map(|item| item.strip_prefix(key))
            }) {
                let distinct = value.parse::<f32>().map_err(|_| Error::InvalidCatalog)?;
                if distinct != 0.0 {
                    data.stadistinct = distinct.into();
                }
            }
            let prior = w.read.get::<Statistic>(data._key)?;
            if prior.as_ref() != Some(&data) {
                w.change(prior.as_ref(), Some(&data))?;
                changed = Some(attr.attrelid);
            }
        }
        if let Some(oid) = changed {
            w.invalidate_relation(oid)?;
        }
        for (definition, target) in &sample.definitions {
            let mut data = definition.analyze(w.read, &sample, *target, notice)?;
            if sample.relation.is_partitioned() {
                data._key = StatisticsData::key_for(definition.oid, true);
                data.stxdinherit = 1;
            }
            let prior = w.read.get::<StatisticsData>(data._key)?;
            if prior.as_ref() != Some(&data) {
                w.change(prior.as_ref(), Some(&data))?;
            }
        }
        edit.ranges = Some(sample.integer_ranges(calls)?);
        Ok(())
    }
}

impl StatisticsSample {
    // Positive keys are storage column IDs. Negative keys identify expression
    // indexes by OID, never by a column number or by their current name.
    fn integer_ranges(
        &self,
        calls: Option<&row_store::RowCall<'_>>,
    ) -> error::Result<Vec<u8>> {
        let mut bounds = std::collections::BTreeMap::new();
        let mut observe = |key: i64, value: &ScalarValue| {
            if let Ok(Some(n)) = value.as_i64() {
                let (min, max) = bounds.entry(key).or_insert((n, n));
                *min = (*min).min(n);
                *max = (*max).max(n);
            }
        };
        for (slot, column) in self.relation.codec().columns().iter().enumerate() {
            if column.column_type.sql_type.is_signed_integer() {
                for row in &self.rows { observe(column.id as i64, &row[slot]); }
            }
        }
        for index in self.relation.indexes().iter().filter(|i| !i.partial) {
            let target = self.relation.index_target(index.oid)?;
            if let [row_store::KeyPart::Expression(expr, _)] = target.parts.as_slice() {
                for row in &self.rows {
                    observe(-i64::from(index.oid), &expr.evaluate_as(row, None, None, calls)?);
                }
            }
        }
        serde_json::to_vec(&bounds).map_err(|_| Error::InvalidCatalog.into())
    }
}

impl Statistics {
    fn analyze(
        &self,
        read: Reader<'_>,
        sample: &StatisticsSample,
        target: usize,
        notice: Option<&dyn Fn(String)>,
    ) -> error::Result<StatisticsData> {
        let columns = sample.relation.codec().columns();
        let slots: Vec<_> = columns.iter().map(|c| c.id).collect();
        let compile = read.compiler.ok_or(Error::UnsupportedConstraint)?;
        let mut dimensions = Vec::new();
        for key in self.keys()? {
            let attr = read.statistics_column(self.stxrelid, key)?;
            let slot = slots
                .iter()
                .position(|&id| id == attr._id as u64)
                .ok_or(Error::InvalidCatalog)?;
            let mut dim = Dimension::new(key, columns[slot].column_type.sql_type.clone());
            let virtual_value = sample
                .relation
                .virtual_columns()
                .expression(slots[slot])
                .map(|expr| compile(expr, &slots))
                .transpose()?;
            for row in &sample.rows {
                if let Some(program) = &virtual_value {
                    dim.push(&program.evaluate_with_notice(row, notice)?)?;
                } else {
                    dim.push(&row[slot])?;
                }
            }
            dimensions.push(dim);
        }
        let (expressions, _) = self.expressions(read)?;
        let mut summaries = Vec::new();
        for (i, mut expr) in expressions.into_iter().enumerate() {
            sample.relation.virtual_columns().expand_row(&mut expr);
            let program = compile(&expr, &slots)?;
            let mut dim = Dimension::new(
                -1 - i as i16,
                expr.sql_type().ok_or(Error::UnsupportedConstraint)?,
            );
            for row in &sample.rows {
                dim.push(&program.evaluate_with_notice(row, notice)?)?;
            }
            let ty = dim.ty.base_type().oid();
            let equality = read
                .resolver()
                .operator_oid(Some("pg_catalog"), "=", ty, ty)?;
            summaries.push(dim.summary(
                sample.count,
                equality,
                target,
            ));
            dimensions.push(dim);
        }
        Ok(super::sample::summarize(
            self,
            &dimensions,
            summaries,
            sample.count,
            target,
        )?)
    }
}

impl StatisticsData {
    pub(super) fn key_for(oid: Oid, inherited: bool) -> i64 {
        (i64::from(oid) << 1) | i64::from(inherited)
    }

    pub(crate) fn validate(&self, read: Reader<'_>) -> Result<(), Error> {
        let definition = read.require::<Statistics>(self.stxoid)?;
        let inherited = read.require::<Class>(definition.stxrelid)?.relkind == "p";
        if self.stxdinherit != i64::from(inherited)
            || self._key != Self::key_for(self.stxoid, inherited)
            || self.stxdexpr.is_some() != definition.stxexprs.is_some()
            || self.stxdndistinct.is_some() != definition.stxkind.contains('d')
            || self.stxddependencies.is_some() && !definition.stxkind.contains('f')
            || self.stxdmcv.is_some() && !definition.stxkind.contains('m')
        {
            return Err(Error::InvalidCatalog);
        }
        for payload in [
            self.stxdndistinct.as_deref().map(str::as_bytes),
            self.stxddependencies.as_deref().map(str::as_bytes),
            self.stxdmcv.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            if !serde_json::from_slice::<serde_json::Value>(payload).is_ok_and(|v| v.is_array()) {
                return Err(Error::InvalidCatalog);
            }
        }
        if let Some(data) = &self.stxdexpr {
            let items =
                sql_types::postgres::decode_text_array(data).ok_or(Error::InvalidCatalog)?;
            if items.len() != definition.expressions(read)?.0.len() {
                return Err(Error::InvalidCatalog);
            }
        }
        Ok(())
    }
}

impl Writer<'_> {
    pub(in crate::edit) fn remove_statistics_data(self, oid: Oid) -> Result<(), Error> {
        for data in self.read.children::<StatisticsData>(Oid(3433), oid)? {
            self.remove(&data)?;
        }
        Ok(())
    }
}
