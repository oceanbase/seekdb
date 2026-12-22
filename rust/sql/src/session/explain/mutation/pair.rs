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

//! Describe the same scan ranges, sort keys and orientation used to build
//! MERGE candidates. Empty partition sets never open a storage cursor.
use super::*;

struct Input<'a> {
    scans: Vec<(String, String)>,
    read: Option<Tree>,
    range: String,
    key: String,
    fields: Vec<String>,
    scan_fields: Vec<String>,
    unique: bool,
    conditions: &'a [String],
}

fn cte_scan(name: &str, alias: &str) -> Tree {
    let suffix = if name == alias {
        String::new()
    } else {
        format!(" {alias}")
    };
    Tree::node(format!("CTE Scan on {name}{suffix}"))
}

pub(super) fn pair_tree(
    pair: &PairJoin,
    verbose: bool,
    analyze: bool,
    common: &[crate::rows::CommonRows],
    definitions: &[Tree],
) -> Result<Tree> {
    let stats = &pair.stats;
    let node = |label: String, rows: Option<u64>| {
        if !analyze {
            Tree::node(label)
        } else if let Some(n) = rows {
            Tree::node(format!("{label} (actual rows={n}.00 loops=1)"))
        } else {
            Tree::node(format!("{label} (never executed)"))
        }
    };
    let mut inputs = Vec::with_capacity(2);
    let mut root = None;
    use crate::session::write::SourceInput;
    for i in 0..2 {
        let side = if i == 0 {
            &pair.target
        } else {
            match &pair.source {
                SourceInput::Scan(side) => side,
                SourceInput::Query { plan, key } => {
                    let mut fields = plan
                        .fields
                        .iter()
                        .map(|(_, _, name)| name.clone())
                        .collect::<Vec<_>>();
                    let read = if plan.count == 1 && !analyze {
                        fields.push(format!("{}.*", plan.alias));
                        let mut scan = if let Some(slot) = plan.cte_slot {
                            let cte = common.get(slot).ok_or_else(sql_error::invalid_row)?;
                            cte_scan(&ident(&cte.name)?, &plan.alias)
                        } else {
                            Tree::node(format!("Subquery Scan on {}", plan.alias))
                        };
                        if verbose {
                            scan.detail(format!("Output: {}", fields.join(", ")));
                        }
                        if let Some(values) = &plan.constants {
                            let mut result = Tree::node("Result");
                            if verbose {
                                result.detail(format!("Output: {}", values.join(", ")));
                            }
                            scan.child(result);
                        }
                        scan
                    } else if !plan.lines.is_empty() {
                        Tree(plan.lines.clone())
                    } else {
                        return Err(sql_error::unsupported());
                    };
                    inputs.push(Input {
                        scans: Vec::new(),
                        read: Some(read),
                        range: String::new(),
                        key: fields[*key].clone(),
                        scan_fields: fields.clone(),
                        fields,
                        unique: false,
                        conditions: &[],
                    });
                    continue;
                }
            }
        };
        let mut label = relation(&side.table, verbose);
        let base = ident(&side.alias)?;
        if side.alias != side.table.name.as_bytes() {
            label.push(' ');
            label.push_str(&base);
        }
        if i == 0 {
            root = Some(node(
                format!("Merge on {label}"),
                Some(stats.returned as u64),
            ));
        }
        let leaves = side.table.leaves();
        let mut scans = Vec::new();
        if side.table.is_partitioned() {
            for (i, leaf) in leaves.iter().enumerate() {
                let range = quote(format!("{}_{}", std::str::from_utf8(&side.alias)?, i + 1));
                let name = format!("{} {range}", relation(leaf, verbose));
                if let Some(root) = &mut root {
                    root.detail(format!("Merge on {name}"));
                }
                scans.push((name, range));
            }
        } else {
            scans.push((label, base.clone()));
        }
        let range = if scans.len() == 1 {
            scans[0].1.clone()
        } else {
            base
        };
        let column = |slot: usize| -> Result<String> {
            let col = &side.table.codec().columns()[slot];
            Ok(qualified(&range, ident(&col.name)?))
        };
        let key = column(side.key)?;
        let mut identity = Vec::new();
        if side.table.is_partitioned() && !scans.is_empty() {
            identity.push(format!("{range}.tableoid"));
        }
        identity.extend(row_identity(&side.table, &range)?);
        let mut fields = side
            .required
            .iter()
            .map(|&idx| column(idx))
            .collect::<Result<Vec<_>>>()?;
        let derived = matches!(&pair.source, SourceInput::Query { plan, .. } if plan.count == 1);
        if derived {
            extend_fields(&mut fields, identity.iter().cloned());
        }
        let mut scan_fields = fields.clone();
        if !scan_fields.contains(&key) {
            scan_fields.push(key.clone());
        }
        if !derived {
            extend_fields(&mut fields, identity.iter().cloned());
            extend_fields(&mut scan_fields, identity);
        }
        inputs.push(Input {
            read: None,
            scans,
            range,
            key,
            fields,
            scan_fields,
            unique: side.unique,
            conditions: &side.conditions,
        });
    }
    let mut root = root.ok_or_else(sql_error::invalid_row)?;
    if analyze && stats.joined > 0 {
        let skipped = stats
            .joined
            .checked_sub(stats.inserted + stats.updated + stats.deleted)
            .ok_or_else(sql_error::invalid_row)?;
        let counts = [
            ("inserted", stats.inserted),
            ("updated", stats.updated),
            ("deleted", stats.deleted),
            ("skipped", skipped),
        ];
        let text = counts
            .into_iter()
            .filter(|(_, n)| *n > 0)
            .map(|(label, n)| format!("{label}={n}"))
            .collect::<Vec<_>>()
            .join(" ");
        root.detail(format!("Tuples: {text}"));
    }
    if pair.source_outer {
        inputs.reverse();
    }
    let kind = match (pair.preserve_outer, pair.preserve_inner) {
        (true, true) => "Full Join",
        (true, false) => "Left Join",
        (false, true) => "Right Join",
        (false, false) => "Join",
    };
    let method = if pair.hash { "Hash" } else { "Merge" };
    let mut join = node(format!("{method} {kind}"), Some(stats.joined));
    if verbose {
        let fields = inputs
            .iter()
            .flat_map(|input| input.fields.iter().cloned())
            .collect::<Vec<_>>();
        join.detail(format!("Output: {}", fields.join(", ")));
        if inputs[1].unique {
            join.detail("Inner Unique: true");
        }
    }
    join.detail(format!(
        "{method} Cond: ({} = {})",
        inputs[0].key, inputs[1].key
    ));
    for (
        i,
        Input {
            read,
            scans,
            range,
            key,
            conditions,
            scan_fields,
            ..
        },
    ) in inputs.into_iter().enumerate()
    {
        let rows = stats.inputs[i].map(|(n, _)| n as u64);
        let output = || format!("Output: {}", scan_fields.join(", "));
        let scan = if let Some(read) = read {
            read
        } else {
            let mut scan = match scans.as_slice() {
                [] => node("Result".into(), rows),
                [(label, _)] => node(format!("Seq Scan on {label}"), rows),
                _ => node("Append".into(), rows),
            };
            if verbose {
                scan.detail(output());
            }
            if scans.is_empty() {
                if verbose {
                    scan.detail(format!("Replaces: Scan on {range}"));
                }
                scan.detail("One-Time Filter: false");
            } else if scans.len() > 1 {
                for (label, _) in scans {
                    scan.child(Tree::node(format!("Seq Scan on {label}")));
                }
            }
            if !conditions.is_empty() {
                scan.detail(format!("Filter: {}", and(conditions)));
                if analyze && stats.removed[i] > 0 {
                    scan.detail(format!("Rows Removed by Filter: {}", stats.removed[i]));
                }
            }
            scan
        };
        if !pair.hash {
            let mut sort = node("Sort".into(), rows.map(|_| stats.sorted[i] as u64));
            if verbose {
                sort.detail(output());
            }
            sort.detail(format!("Sort Key: {key}"));
            if let Some((_, bytes)) = stats.inputs[i].filter(|_| analyze) {
                sort.detail(format!(
                    "Sort Method: quicksort  Memory: {}kB",
                    bytes.div_ceil(1024)
                ));
            }
            sort.child(scan);
            join.child(sort);
        } else if i == 1 {
            let mut hash = node("Hash".into(), rows);
            if verbose {
                hash.detail(output());
            }
            hash.child(scan);
            join.child(hash);
        } else {
            join.child(scan);
        }
    }
    for (cte, tree) in common.iter().zip(definitions) {
        root.subplan(&format!("CTE {}", ident(&cte.name)?), tree);
    }
    let mut correlated = Vec::new();
    for (idx, probe) in pair.probes().enumerate() {
        let mut read = cte_scan(&probe.name, &probe.alias);
        if verbose {
            read.detail(format!("Output: {}", probe.output));
        }
        if !probe.condition.is_empty() {
            read.detail(format!("Filter: {}", probe.condition));
        }
        if probe.limit.is_some() {
            let mut limit = Tree::node("Limit");
            if verbose {
                if probe.column_output {
                    limit.detail(format!("Output: {}", probe.output));
                } else {
                    limit.detail(format!("Output: ({})", probe.output));
                }
            }
            limit.child(read);
            read = limit;
        }
        let id = idx + 1;
        if probe.correlated {
            correlated.push((id, read));
        } else {
            root.subplan(&format!("InitPlan expr_{id}"), &read);
        }
    }
    root.child(join);
    for (id, read) in correlated {
        root.subplan(&format!("SubPlan expr_{id}"), &read);
    }
    Ok(root)
}
