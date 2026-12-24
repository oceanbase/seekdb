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

//! Compress sampled values to per-column codes before computing joint
//! frequencies. NULL is a distinct code for multivariate grouping, but is
//! excluded from the scalar distinct estimate.
use super::{Attribute, Error, Reader, Statistic, Statistics, StatisticsData};
use sql_types::{
    postgres::{encode_text_array, Oid},
    SqlType,
};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use values::{ScalarValue, ScalarValueView};

// The root is the worst retained candidate: lowest frequency, then
// greatest code. Break ties before discarding rows, even for unordered input.
fn most_common<K: Ord>(
    values: impl Iterator<Item = (K, usize)>, target: usize,
) -> impl Iterator<Item = (K, usize)> {
    let mut best = BinaryHeap::new();
    if target != 0 {
        for (key, count) in values {
            let candidate = (Reverse(count), key);
            if best.len() < target {
                best.push(candidate);
            } else if let Some(mut worst) = best.peek_mut() {
                if candidate < *worst {
                    *worst = candidate;
                }
            }
        }
    }
    best.into_sorted_vec().into_iter().map(|(Reverse(count), key)| (key, count))
}

pub(super) struct Dimension {
    attribute: i16,
    pub(super) ty: SqlType,
    codes: Vec<u32>,
    dictionary: HashMap<Vec<u8>, u32>,
    values: Vec<Option<String>>,
    counts: Vec<usize>,
    width: usize,
}

impl Dimension {
    pub(super) fn new(attribute: i16, ty: SqlType) -> Self {
        Self {
            attribute,
            ty,
            codes: Vec::new(),
            dictionary: HashMap::new(),
            values: vec![None],
            counts: vec![0],
            width: 0,
        }
    }

    pub(super) fn push(&mut self, value: &ScalarValue) -> Result<(), Error> {
        let ty = self.ty.base_type();
        let code = if value.is_null() {
            0
        } else {
            let view = value.view(ty).map_err(|_| Error::UnsupportedConstraint)?;
            let len = ty.oid().len_bytes();
            self.width += if len > 0 {
                len as usize
            } else {
                value
                    .as_bytes()
                    .ok()
                    .flatten()
                    .map_or_else(|| value.retained_payload_bytes(), <[u8]>::len)
            };
            let key = if let ScalarValueView::NamedEnum { member, .. } = view {
                member.0.to_be_bytes().to_vec()
            } else {
                row_store::equality_key(std::slice::from_ref(value))
                    .map_err(|_| Error::UnsupportedConstraint)?
                    .ok_or(Error::InvalidCatalog)?
            };
            *self.dictionary.entry(key).or_insert_with(|| {
                let code = self.values.len() as u32;
                self.values.push(Some(display(view)));
                self.counts.push(0);
                code
            })
        };
        self.codes.push(code);
        self.counts[code as usize] += 1;
        Ok(())
    }

    fn estimates(&self, population: u64) -> (f32, usize, f32) {
        let rows = self.codes.len();
        let nulls = self.counts[0];
        let present = rows - nulls;
        let null_frac = nulls as f32 / rows as f32;
        let width = self.width.checked_div(present).unwrap_or(0);
        let singletons = self.counts[1..].iter().filter(|&&count| count == 1).count();
        let estimate = distinct(self.dictionary.len(), singletons, rows, population);
        let n_distinct = if estimate as f64 > population as f64 * 0.1 {
            -(estimate as f32 / population as f32)
        } else {
            estimate as f32
        };
        (null_frac, width, n_distinct)
    }

    fn common(&self, target: usize) -> Vec<usize> {
        let candidates = self.counts.iter().copied().enumerate().skip(1)
            .filter(|&(i, count)| {
                count > 1 && self.values[i].as_ref().is_some_and(|v| v.len() <= 1024)
            });
        most_common(candidates, target).map(|(i, _)| i).collect()
    }

    pub(super) fn summary(&self, population: u64, equality: Option<Oid>, target: usize) -> String {
        let rows = self.codes.len();
        let (null_frac, width, n_distinct) = self.estimates(population);
        // pg_statistic's six fixed fields followed by five slots each for
        // kind, operator, collation, numbers and values. No relation owns an
        // expression attribute. Uncollected slot payloads are SQL NULL.
        let mut fields = vec![
            "0".to_owned(),
            "0".into(),
            "f".into(),
            null_frac.to_string(),
            width.to_string(),
            n_distinct.to_string(),
        ];
        fields.resize(21, "0".into());
        fields.resize(31, String::new());
        if let Some(operator) = equality {
            let common = self.common(target);
            if !common.is_empty() {
                fields[6] = "1".into();
                fields[11] = operator.0.to_string();
                fields[16] = self.ty.collation_oid().0.to_string();
                fields[21] = encode_text_array(
                    common
                        .iter()
                        .map(|&i| (self.counts[i] as f32 / rows as f32).to_string()),
                );
                fields[26] =
                    encode_text_array(common.into_iter().filter_map(|i| self.values[i].clone()));
            }
        }
        let mut record = vec![b'('];
        for (i, field) in fields.iter().enumerate() {
            if i != 0 {
                record.push(b',');
            }
            if !field.is_empty() {
                values::record::append(&mut record, field.as_bytes());
            }
        }
        record.push(b')');
        String::from_utf8(record).expect("record fields are UTF-8")
    }

    /// Use the same per-value codes for the MCV list and the histogram.
    /// The latter describes only the remaining (non-null, non-MCV) rows.
    pub(super) fn column_stats(
        &self, read: Reader<'_>, attr: &Attribute, population: u64,
        rows: &[Vec<ScalarValue>], slot: usize,
    ) -> Result<Statistic, Error> {
        let (null_frac, width, distinct) = self.estimates(population);
        let target = attr.attstattarget.unwrap_or(100) as usize;
        let ty = self.ty.base_type();
        let oid = ty.oid();
        let operator = |name| read.resolver().operator_oid(Some("pg_catalog"), name, oid, oid);
        let mut stats = Statistic {
            _key: attr._key, starelid: attr.attrelid, staattnum: attr.attnum, stainherit: 0,
            stanullfrac: null_frac.into(), stawidth: width as i64, stadistinct: distinct.into(),
            stakind1: 0, stakind2: 0, stakind3: 0, stakind4: 0, stakind5: 0,
            staop1: Oid::INVALID, staop2: Oid::INVALID, staop3: Oid::INVALID, staop4: Oid::INVALID, staop5: Oid::INVALID,
            stacoll1: Oid::INVALID, stacoll2: Oid::INVALID, stacoll3: Oid::INVALID, stacoll4: Oid::INVALID, stacoll5: Oid::INVALID,
            stanumbers1: None, stanumbers2: None, stanumbers3: None, stanumbers4: None, stanumbers5: None,
            stavalues1: None, stavalues2: None, stavalues3: None, stavalues4: None, stavalues5: None,

        };
        let mut omitted = vec![false; self.values.len()];
        omitted[0] = true;
        if let Some(eq) = operator("=")? {
            let common = self.common(target);
            if !common.is_empty() {
                stats.stakind1 = 1;
                stats.staop1 = eq;
                stats.stacoll1 = attr.attcollation;
                stats.stanumbers1 = Some(encode_text_array(common.iter().map(|&i| {
                    (self.counts[i] as f32 / rows.len() as f32).to_string()
                })));
                stats.stavalues1 = Some(encode_text_array(common.iter().filter_map(|&i| {
                    omitted[i] = true;
                    self.values[i].clone()
                })));
            }
        }
        let Some(lt) = operator("<")? else { return Ok(stats) };
        let usable = |code: usize| !omitted[code] && self.values[code].as_ref().is_some_and(|v| v.len() <= 1024);
        let bins = (1..self.values.len()).filter(|&i| usable(i)).count().min(target + 1);
        if bins < 2 {
            return Ok(stats);
        }
        let mut ordered = Vec::new();
        for (&code, row) in self.codes.iter().zip(rows) {
            if usable(code as usize) {
                let value = row[slot].view(ty).map_err(|_| Error::UnsupportedConstraint)?;
                ordered.push((value, code as usize));
            }
        }
        // Keep the scalar estimates even when no ordering is available.
        let mut comparable = true;
        ordered.sort_unstable_by(|a, b| a.0.compare(b.0).unwrap_or_else(|_| {
            comparable = false;
            std::cmp::Ordering::Equal
        }));
        if !comparable {
            return Ok(stats);
        }
        let bounds = encode_text_array((0..bins).filter_map(|i| {
            let index = i * (ordered.len() - 1) / (bins - 1);
            self.values[ordered[index].1].clone()
        }));
        if stats.stakind1 == 0 {
            stats.stakind1 = 2;
            stats.staop1 = lt;
            stats.stacoll1 = attr.attcollation;
            stats.stavalues1 = Some(bounds);
        } else {
            stats.stakind2 = 2;
            stats.staop2 = lt;
            stats.stacoll2 = attr.attcollation;
            stats.stavalues2 = Some(bounds);
        }
        Ok(stats)
    }
}

fn display(value: ScalarValueView<'_>) -> String {
    match value {
        ScalarValueView::Null(_) => unreachable!(),
        ScalarValueView::Signed {
            value, declaration, ..
        } if declaration.oid() == Oid::BOOL => (value != 0).to_string(),
        ScalarValueView::Signed { value, .. } => value.to_string(),
        ScalarValueView::Float32 { value, .. } => value.to_string(),
        ScalarValueView::Float64 { value, .. } => value.to_string(),
        ScalarValueView::Decimal { value, .. } => value.to_sql_text(),
        ScalarValueView::NamedEnum { member, .. } => member.0.to_string(),
        ScalarValueView::Text { bytes, .. } => String::from_utf8_lossy(bytes).into_owned(),
        ScalarValueView::Binary { bytes, .. } => {
            let mut hex = String::from("\\x");
            for byte in bytes {
                use std::fmt::Write;
                write!(hex, "{byte:02x}").unwrap();
            }
            hex
        }
    }
}

// Haas and Stokes Duj1 estimator. Full scans yield the exact group count.
fn distinct(groups: usize, singletons: usize, sample: usize, population: u64) -> u64 {
    if sample as u64 == population || groups == 0 {
        return groups as u64;
    }
    let n = sample as f64;
    let denominator = n - singletons as f64 + singletons as f64 * n / population as f64;
    ((n * groups as f64 / denominator).round() as u64).clamp(groups as u64, population)
}

type Group = [u32; 8];

fn groups(dims: &[Dimension], mask: usize) -> HashMap<Group, usize> {
    let mut groups = HashMap::new();
    for row in 0..dims[0].codes.len() {
        let mut key = [0; 8];
        for (index, dim) in dims.iter().enumerate() {
            if mask & (1 << index) != 0 {
                key[index] = dim.codes[row];
            }
        }
        *groups.entry(key).or_default() += 1;
    }
    groups
}

// Measure the fraction of sampled rows whose determinant values map to
// exactly one dependent value. Conflicting groups contribute zero.
fn degree(groups: &HashMap<Group, usize>, dependent: usize, n: usize) -> f64 {
    let mut by_source = HashMap::new();
    for (&key, &count) in groups {
        let mut source = key;
        source[dependent] = 0;
        by_source
            .entry(source)
            .and_modify(|v| *v = 0)
            .or_insert(count);
    }
    by_source.values().sum::<usize>() as f64 / n as f64
}

fn common_values(
    dims: &[Dimension],
    groups: HashMap<Group, usize>,
    target: usize,
) -> Result<Vec<u8>, Error> {
    let n = dims[0].codes.len() as f64;
    let items = most_common(groups.into_iter(), target).map(|(key, count)| {
        let mut base = 1.0;
        let values: Vec<_> = dims.iter().zip(key).map(|(dim, code)| {
            base *= dim.counts[code as usize] as f64 / n;
            &dim.values[code as usize]
        }).collect();
        serde_json::json!({"values": values, "frequency": count as f64 / n, "base_frequency": base})
    }).collect::<Vec<_>>();
    serde_json::to_vec(&items).map_err(|_| Error::InvalidCatalog)
}

pub(super) fn summarize(
    def: &Statistics,
    dims: &[Dimension],
    summaries: Vec<String>,
    population: u64,
    target: usize,
) -> Result<StatisticsData, Error> {
    let n = dims[0].codes.len();
    let all = (1 << dims.len()) - 1;
    let mut counts = Vec::new();
    let mut dependencies = Vec::new();
    let mut mcv = None;
    for mask in 1usize..=all {
        let joint = mask == all && def.stxkind.contains('m');
        if mask.count_ones() < 2
            || !(joint || def.stxkind.contains('d') || def.stxkind.contains('f'))
        {
            continue;
        }
        let groups = groups(dims, mask);
        let members: Vec<_> = (0..dims.len()).filter(|i| mask & (1 << i) != 0).collect();
        let attrs: Vec<_> = members.iter().map(|&i| dims[i].attribute).collect();
        if def.stxkind.contains('d') {
            let singletons = groups.values().filter(|&&count| count == 1).count();
            let estimate = distinct(groups.len(), singletons, n, population);
            counts.push(format!(
                r#"{{"attributes": {attrs:?}, "ndistinct": {estimate}}}"#
            ));
        }
        if def.stxkind.contains('f') {
            for (pos, &dependent) in members.iter().rev().enumerate() {
                let fraction = degree(&groups, dependent, n);
                if fraction == 0.0 {
                    continue;
                }
                let mut determinant = attrs.clone();
                let column = determinant.remove(attrs.len() - pos - 1);
                dependencies.push(format!(r#"{{"attributes": {determinant:?}, "dependency": {column}, "degree": {fraction:.6}}}"#));
            }
        }
        if joint {
            mcv = Some(common_values(dims, groups, target)?);
        }
    }
    let list = |items: Vec<String>| (!items.is_empty()).then(|| format!("[{}]", items.join(", ")));
    Ok(StatisticsData {
        _key: StatisticsData::key_for(def.oid, false),
        stxoid: def.oid,
        stxdinherit: 0,
        stxdndistinct: list(counts),
        stxddependencies: list(dependencies),
        stxdmcv: mcv,
        stxdexpr: (!summaries.is_empty()).then(|| encode_text_array(summaries)),
    })
}
