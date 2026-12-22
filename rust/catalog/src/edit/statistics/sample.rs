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
use super::{Error, Statistics, StatisticsData};
use sql_types::{
    postgres::{encode_text_array, Oid},
    SqlType,
};
use std::collections::HashMap;
use values::{ScalarValue, ScalarValueView};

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
                row_store::equality_key(std::slice::from_ref(value), &[row_store::KeyFormat::new(ty)])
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

    pub(super) fn summary(&self, population: u64, equality: Option<Oid>, target: usize) -> String {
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
            let mut common = (1..self.counts.len())
                .filter(|&i| {
                    self.counts[i] > 1 && self.values[i].as_ref().is_some_and(|v| v.len() <= 1024)
                })
                .collect::<Vec<_>>();
            common.sort_unstable_by_key(|&i| (std::cmp::Reverse(self.counts[i]), i));
            common.truncate(target);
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
    let mut ranked: Vec<_> = groups.into_iter().collect();
    ranked.sort_unstable_by_key(|&(key, count)| (std::cmp::Reverse(count), key));
    let items = ranked.into_iter().take(target).map(|(key, count)| {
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
) -> Result<StatisticsData, Error> {
    let n = dims[0].codes.len();
    let all = (1 << dims.len()) - 1;
    let mut counts = Vec::new();
    let mut dependencies = Vec::new();
    let mut mcv = None;
    let target = def.stxstattarget.unwrap_or(100) as usize;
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
