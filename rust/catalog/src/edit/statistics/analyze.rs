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
    definitions: Vec<(Statistics, usize)>,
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
        default_target: i64,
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
            let effective = row.stxstattarget.unwrap_or(default_target) as usize;
            target = target.max(effective);
            definitions.push((row, effective));
        }
        if definitions.is_empty() && (!columns.is_empty() || default_target == 0) {
            return Ok(None);
        }
        target = target.max(default_target.max(1) as usize);
        let relation = read.cached_relation(&edit.before, || read.open(&edit.before))?;
        let capacity = 300 * target;
        Ok(Some(StatisticsSample {
            relation,
            definitions,
            capacity,
            random: RandomState::new(),
            count: 0,
            rows: Vec::new(),
        }))
    }

    pub fn publish_statistics(
        &self,
        edit: TableEdit,
        sample: StatisticsSample,
        notice: Option<&dyn Fn(String)>,
    ) -> error::Result<()> {
        if sample.rows.is_empty() {
            return Ok(self.publish_cardinality(edit, 0, Some(Vec::new()))?);
        }
        let w = self.writer();
        for (definition, target) in &sample.definitions {
            let data = definition.analyze(w.read, &sample, *target, notice)?;
            let prior = w.read.get::<StatisticsData>(data._key)?;
            if prior.as_ref() != Some(&data) {
                w.change(prior.as_ref(), Some(&data))?;
            }
        }
        self.publish_cardinality(edit, sample.count, Some(sample.integer_ranges()?))?;
        Ok(())
    }
}

impl StatisticsSample {
    // Positive keys are storage column IDs. Negative keys identify expression
    // indexes by OID, never by a column number or by their current name.
    fn integer_ranges(&self) -> error::Result<Vec<u8>> {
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
                for row in &self.rows { observe(-i64::from(index.oid), &expr.evaluate(row)?); }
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
