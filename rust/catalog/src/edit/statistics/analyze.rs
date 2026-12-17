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
    definitions: Vec<Statistics>,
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
    pub fn statistics_sample(
        &self,
        edit: &TableEdit,
        columns: &[&str],
    ) -> Result<Option<StatisticsSample>, Error> {
        let read = self.writer().read;
        let mut definitions = Vec::new();
        let mut target = 0;
        for row in read.children::<Statistics>(Oid(3379), edit.table().oid)? {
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
            target = target.max(row.stxstattarget.unwrap_or(100));
            definitions.push(row);
        }
        let mut indexes = Vec::new();
        if columns.is_empty() {
            for index in &edit.table().indexes {
                if index.ready && (index.predicate.is_some()
                    || index.parts.iter().any(|p| matches!(p, crate::IndexPart::Expression(..))))
                {
                    indexes.push(index.oid);
                    target = target.max(100);
                }
            }
        }
        if definitions.is_empty() && indexes.is_empty() {
            return Ok(None);
        }
        let relation = read.cached_relation(&edit.before, || read.open(&edit.before))?;
        let capacity = 300 * target as usize;
        Ok(Some(StatisticsSample {
            relation,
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
        sample: StatisticsSample,
        notice: Option<&dyn Fn(String)>,
    ) -> error::Result<u64> {
        let w = self.writer();
        // Use the same predicate and key projection as the index build.
        // For partial indexes estimate the population from matching tuples.
        for id in &sample.indexes {
            let target = sample.relation.index_target(*id)?;
            let codec = sample.relation.codec();
            let mut matches = 0u64;
            for row in &sample.rows {
                let primary = row_store::row_key(codec, row)?;
                let entries = target.entries_with_notice(codec, &primary, row, notice)?;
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
            return Ok(0);
        }
        for definition in &sample.definitions {
            let data = definition.analyze(w.read, &sample, notice)?;
            let prior = w.read.get::<StatisticsData>(data._key)?;
            if prior.as_ref() != Some(&data) {
                w.change(prior.as_ref(), Some(&data))?;
            }
        }
        Ok(sample.count)
    }
}

impl Statistics {
    fn analyze(
        &self,
        read: Reader<'_>,
        sample: &StatisticsSample,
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
                self.stxstattarget.unwrap_or(100) as usize,
            ));
            dimensions.push(dim);
        }
        Ok(super::sample::summarize(
            self,
            &dimensions,
            summaries,
            sample.count,
        )?)
    }
}

impl StatisticsData {
    pub(super) fn key_for(oid: Oid, inherited: bool) -> i64 {
        (i64::from(oid) << 1) | i64::from(inherited)
    }

    pub(crate) fn validate(&self, read: Reader<'_>) -> Result<(), Error> {
        let definition = read.require::<Statistics>(self.stxoid)?;
        if self.stxdinherit != 0
            || self._key != Self::key_for(self.stxoid, false)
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
