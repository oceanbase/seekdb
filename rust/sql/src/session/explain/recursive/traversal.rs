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

//! Label generated traversal fields on the same bound inputs used by the
//! iterative CTE executor. Keep expression names separate from scan choices.
use super::*;
use super::super::relational::Range;
use executor::plan::{PrimaryKeySelection, PrimaryScan, ScanAccess};
use parser::query::CommonTable;
use crate::SelectColumn;

#[derive(Default)]
pub(super) struct Description {
    aliases: Vec<Vec<u8>>,
    width: usize,
    search: Vec<usize>,
    cycle: Vec<usize>,
}

impl Description {
    pub(super) fn plan(
        &mut self, def: &CommonTable<'_>, access: &Access<'_>, part: QuerySource<'_>,
        types: Parameters<'_>, verbose: bool, seed: bool,
    ) -> error::Result<(Vec<SelectColumn>, Path)> {
        let syntax = part.node.as_query().ok_or_else(sql_error::unsupported)?;
        if seed {
            self.aliases = syntax.sources().iter().filter_map(|src| {
                let table = src.as_named_query_table()?;
                Some(table.alias.unwrap_or(table.name).as_text().to_vec())
            }).collect();
            let (columns, path) = ordinary::plan(access, part, types, verbose)?;
            let mut path = path.ok_or_else(sql_error::unsupported)?;
            self.width = columns.len();
            let names = columns.iter().enumerate().map(|(i, c)| {
                def.columns.get(i).map_or(c.name.as_slice(), |a| a.as_text())
            }).collect::<Vec<_>>();
            (self.search, self.cycle) = binding::traversal_columns(def, &names)?;
            self.extend(def, &mut path, &[], verbose).ok_or_else(sql_error::unsupported)?;
            Ok((columns, path))
        } else {
            let (columns, mut path) = if syntax.sources().len() == 2 {
                let resolver = access.resolver()?;
                let analyzed = select::analyze_select(resolver, b"", part,
                    select::SelectPurpose::Execute(types), || Ok(access))?;
                let join = Join::capture(access, &analyzed.query, def, &self.aliases)
                    .ok_or_else(sql_error::unsupported)?;
                let plan = analyzed.plan(resolver)?;
                let path = join.render(access, plan.root(), verbose).ok_or_else(sql_error::unsupported)?;
                (plan.columns().to_vec(), path)
            } else {
                super::plan(access, part, types, Some(def.name.as_text()), verbose)?
            };
            if path.output.len() < self.width { return Err(sql_error::unsupported()); }
            let parent = path.output.split_off(self.width);
            self.extend(def, &mut path, &parent, verbose).ok_or_else(sql_error::unsupported)?;
            Ok((columns, path))
        }
    }

    fn extend(&self, def: &CommonTable<'_>, path: &mut Path, parent: &[String], verbose: bool) -> Option<()> {
        let fields = |slots: &[usize]| -> Option<String> {
            Some(slots.iter().map(|&i| path.output.get(i).cloned()).collect::<Option<Vec<_>>>()?.join(", "))
        };
        let search = fields(&self.search)?;
        let cycle = fields(&self.cycle)?;
        // Fold literal integer keys only on a constant Result node.
        let constant = |fields: &str| path.name == "Result"
            && fields.split(", ").all(|s| s.parse::<i64>().is_ok());
        let array = |keys: &str, parent: Option<&String>| {
            if let Some(prior) = parent {
                format!("array_cat({prior}, ARRAY[ROW({keys})])")
            } else if constant(keys) {
                let record = format!("({})", keys.replace(", ", ","));
                format!("'{}'::record[]", sql_types::postgres::encode_text_array([record]))
            } else {
                format!("ARRAY[ROW({keys})]")
            }
        };
        if let Some(s) = def.search {
            let seq = if !s.breadth {
                array(&search, parent.first())
            } else if let Some(prior) = parent.first() {
                format!(r#"ROW(int8inc(({prior})."*DEPTH*"), {search})"#)
            } else if constant(&search) {
                format!("'(0,{})'::record", search.replace(", ", ","))
            } else {
                format!("ROW('0'::bigint, {search})")
            };
            path.output.push(seq);
        }
        if let Some(c) = def.cycle {
            if c.values.is_some() { return None; }
            let trail = array(&cycle, parent.last());
            let flag = if let Some(prior) = parent.last() {
                let mark = parent.get(parent.len().checked_sub(2)?)?;
                let filter = format!("(NOT {mark})");
                let scan = if path.inputs.is_empty() { &mut *path } else {
                    path.inputs.last_mut()?.inputs.first_mut()?
                };
                let filter = match scan.filter.take() {
                    Some(("Filter", other)) => format!("({filter} AND {other})"),
                    None => filter,
                    _ => return None,
                };
                scan.filter = Some(("Filter", filter));
                format!("CASE WHEN (ROW({cycle}) = ANY ({prior})) THEN true ELSE false END")
            } else { "false".to_owned() };
            path.output.extend([flag, trail]);
        }
        if !verbose { path.output.clear(); }
        Some(())
    }
}

struct Join {
    base: Range,
    qualifier: String,
    fields: Vec<String>,
    work: Source,
    output: Vec<String>,
    state: Vec<String>,
}

impl Join {
    fn capture(access: &Access<'_>, q: &Query<'_>, def: &CommonTable<'_>, used: &[Vec<u8>]) -> Option<Self> {
        let [left, right] = q.relations.as_slice() else { return None };
        if q.filter.len() != 1 || !matches!(q.filter[0], query::Predicate::Compare { .. }) {
            return None;
        }
        let table = left.named_table()?;
        let resolver = access.resolver().ok()?;
        let mut alias = std::str::from_utf8(left.visible_name()).ok()?.to_owned();
        if used.iter().any(|s| s == left.visible_name()) {
            let prefix = alias;
            alias = (1..).map(|n| format!("{prefix}_{n}"))
                .find(|s| !used.iter().any(|v| v == s.as_bytes()) && s.as_bytes() != right.visible_name())?;
        }
        let base = Range::new(left)?.with_alias(alias.clone());
        let alias = quote(alias);
        let fields = resolver.plan_attributes(table.id).ok()?.into_iter()
            .map(|c| format!("{alias}.{c}")).collect::<Vec<_>>();
        let name = def.name.as_text();
        if right.named_table()?.name != name { return None; }
        let slot = access.common.iter().position(|t| t.name == name)?;
        let work = source(access, slot, right.visible_name(), Some(name))?;
        let mut output = Vec::new();
        let mut state = Vec::new();
        for target in &q.projection {
            let query::Expr::Column(query::ColumnRef::Column(var)) = &target.expression else { return None };
            if var.relation.0 == 0 {
                // A heap uses catalog column identifiers, whereas a spool
                // numbers its projected columns from one.
                let field = resolver.plan_term(None, q, &target.expression, false).ok()?;
                output.push(format!("{alias}.{field}"));
            } else {
                let i = var.catalog_id()?.0.checked_sub(1)? as usize;
                let col = work.scan.output.get(i)?;
                if !def.cycle.is_some_and(|c| ident(c.mark.as_text()).as_ref() == work.columns.get(i))
                    && !state.contains(col) { state.push(col.clone()); }
                output.push(col.clone());
            }
        }
        Some(Self { base, qualifier: alias, fields, work, output, state })
    }

    fn render(mut self, access: &Access<'_>, node: &Node, verbose: bool) -> Option<Path> {
        let Node::Join { outer, inner: Inner::Table(rhs), method: JoinMethod::Merge { keys }, .. }
            = bare(node) else { return None };
        let Node::Scan { table, access: ScanAccess::Table(PrimaryScan::Serial(PrimaryKeySelection::Full)) }
            = bare(outer) else { return None };
        if rhs.common_slot() != Some(self.work.slot) { return None; }
        let [(a,b)] = keys.as_slice() else { return None };
        // The heap slot counts hidden storage columns, unlike SELECT *.
        let binding = access.binding(table).ok()?;
        let name = ident(&binding.table.codec().columns().get(a.0)?.name)?;
        let l = format!("{}.{name}", self.qualifier);
        let r = self.work.scan.output.get(b.0)?.clone();
        if !self.state.contains(&r) { self.state.push(r.clone()); }
        self.work.scan.output = self.state;
        let scan = Path::new(self.base.scan(access, table, verbose)?, self.fields);
        let mut join = Path::new("Merge Join".into(), self.output);
        join.filter = Some(("Merge Cond", format!("({l} = {r})")));
        for (scan, key) in [(scan, l), (self.work.scan, r)] {
            let mut sort = Path::new("Sort".into(), scan.output.clone());
            sort.filter = Some(("Sort Key", key));
            sort.inputs.push(scan);
            join.inputs.push(sort);
        }
        Some(join)
    }
}
