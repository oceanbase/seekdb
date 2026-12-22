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

//! Explain partitionwise joins using the selected scan handles.
use super::super::quote;
use super::*;
use scalar::PhysicalExprKind as Kind;
mod chain;
mod pruned;
mod bitmap;
mod star;
mod full_chain;
mod levels;
mod global;
mod external;
mod driver;
mod merge;
mod record;
mod grouped;
mod independent;
mod probe;
mod nested;
mod ordered_key;

pub(in crate::session::explain) struct Labels {
    ranges: Vec<Range>,
    using: Vec<String>,
    targets: Vec<String>,
    having: Vec<String>,
    independent: Option<independent::Terms>,
    empty_fields: Vec<String>,
}

fn restriction(access: &Access<'_>, scan: &Node, expr: &scalar::PhysicalExpr) -> Option<String> {
    if matches!(expr.kind(), Kind::Or(_) | Kind::And(_)) {
        return predicate(expr, &|s| ordered::input_name(access, scan, s));
    }
    if let Kind::IsNull(input) = expr.kind() {
        let name = ordered::input_name(access, scan, input.input_slot()?.0)?;
        return Some(format!("({name} IS NULL)"));
    }
    if let Kind::In { input, members, all: false, .. } = expr.kind() {
        if input.result_type().oid() != sql_types::Oid::TEXT { return None; }
        let input = match input.kind() {
            Kind::Convert { input } if input.result_type().oid() == sql_types::Oid::TEXT => input,
            _ => input,
        };
        let name = ordered::input_name(access, scan, input.input_slot()?.0)?;
        let values = members.iter().map(|item| {
            let Kind::Constant(v) = item.kind() else { return None };
            Some(std::str::from_utf8(v.as_bytes().ok()??).ok()?.to_owned())
        }).collect::<Option<Vec<_>>>()?;
        let array = sql_types::postgres::encode_text_array(values).replace('\'', "''");
        return Some(format!("({name} = ANY ('{array}'::text[]))"));
    }
    let Kind::Call {
        function,
        arguments,
        ..
    } = expr.kind()
    else {
        return None;
    };
    let [a, b] = arguments.as_ref() else {
        return None;
    };
    let term = |arg: &scalar::PhysicalExpr| match arg.kind() {
        Kind::Constant(v) => Some(v.as_i64().ok()??.to_string()),
        Kind::Call { .. } => ordered_key::calculation(arg,&|s|ordered::input_name(access,scan,s)),
        _ => ordered::input_name(access, scan, arg.input_slot()?.0),
    };
    Some(format!(
        "({} {} {})",
        term(a)?,
        function.comparison()?.symbol(),
        term(b)?
    ))
}

fn leaf(
    access: &Access<'_>,
    range: &Range,
    number: usize,
    node: &Node,
    slot: usize,
) -> Option<(Vec<String>, String)> {
    if let Node::Filter { input, predicates } = node {
        if singleton::items(input).is_some() {
            let (mut lines, key) = leaf(access, range, number, input, slot)?;
            let mut labels = Vec::new();
            if let Some(prev) = lines.last().and_then(|s| s.strip_prefix("  Filter: ")) {
                labels.push(prev.to_owned());
                lines.pop();
            }
            for p in predicates {
                labels.push(restriction(access, input, p)?);
            }
            lines.push(format!("  Filter: {}", conjunction(&labels)));
            return Some((lines, key));
        }
    }
    if let Some((input, items)) = singleton::items(node) {
        return match items.get(slot)? {
            ProjectionItem::Forward(field) => leaf(access, range, number, input, field.0),
            ProjectionItem::Compute { expr, .. } => {
                let scan = project(input);
                let lines = leaf(access, range, number, scan, 0)?.0;
                let name = ordered_key::calculation(expr, &|s| Some(leaf(access, range, number, input, s)?.1))?;
                Some((lines, name))
            }
            ProjectionItem::Constant(_) => None,
        };
    }
    if let Node::Append { children } = node {
        let mut lines = vec!["Append".into()];
        for (i, scan) in children.iter().enumerate() {
            child(&mut lines, leaf(access, range, i + 1, scan, slot)?.0);
        }
        let mut first = children.first()?;
        if let Node::Filter { input, .. } = first {
            first = input;
        }
        let name = ordered::input_name(access, first, slot)?;
        return Some((lines, format!("{}.{name}", quote(range.alias.clone()))));
    }
    let alias = if number == 0 {
        range.alias.clone()
    } else {
        format!("{}_{number}", range.alias)
    };
    let range = Range {
        schema: range.schema.clone(),
        alias: alias.clone(),
    };
    let (scan, filters) = match node {
        Node::Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
        _ => (node, &[][..]),
    };
    let Node::Scan { table, .. } = scan else {
        return None;
    };
    if !access.binding(table).ok()?.table.is_partitioned() {
        return None;
    }
    let mut lines = vec![range.path(access, scan, false)?];
    if !filters.is_empty() {
        let labels = filters
            .iter()
            .map(|p| restriction(access, scan, p))
            .collect::<Option<Vec<_>>>()?;
        lines.push(format!("  Filter: {}", conjunction(&labels)));
    }
    let key = format!(
        "{}.{}",
        quote(alias),
        ordered::input_name(access, scan, slot)?
    );
    Some((lines, key))
}

impl Labels {
    pub(in crate::session::explain) fn capture(
        r: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
    ) -> Option<Self> {
        if let Some(ranges)=driver::ranges(q) {
            return Some(Self{ ranges, using:vec![],targets:vec![],having:vec![],independent:None,empty_fields:vec![] });
        }
        let child = if q.relations.len() == 1 || q.relations.len() == 2 && q.subqueries.len() == 1 {
            let [query] = q.subqueries.as_slice() else {
                return None;
            };
            let [child] = query.relations.as_slice() else {
                return None;
            };
            Some(child)
        } else if q.relations.len() > 1 {
            None
        } else {
            return None;
        };
        let mut ranges = Vec::new();
        for entry in q.relations.iter().chain(child) {
            if let RangeTableEntry::Derived { query, .. } = entry {
                for source in &query.relations {
                    ranges.push(Range::new(source)?)
                }
            } else {
                ranges.push(Range::new(entry)?);
            }
        }
        let targets = q
            .projection
            .iter()
            .map(|t| {
                let mut text = r.expanded_plan_term(q, &t.expression, true).ok()?;
                if let Expr::Aggregate(agg) = &t.expression {
                    if let [Expr::Call { function: query::Function::WholeRow(rel,0), .. }] = agg.arguments.as_slice() {
                        if let RangeTableEntry::Table(table) = q.relations.get(rel.0)? {
                            let name = quote(String::from_utf8(table.name.clone()).ok()?);
                            let row = format!("{}.*",quote(ranges.get(rel.0)?.alias.clone()));
                            text = text.replace(&row,&format!("(({row})::{name})"));
                        }
                    }
                }
                Some(match &t.expression {
                    Expr::Call { function: query::Function::Procedure(p), .. } if p.operator.is_some() =>
                        format!("({text})"),
                    _ => text,
                })
            })
            // Aggregate sort keys come from the input projection, even
            // when an aggregate target cannot be formatted as a scalar.
            .collect::<Option<_>>().unwrap_or_default();
        let empty_fields = match q.relations.first()? {
            RangeTableEntry::Derived { query, .. } if crate::select::empty_filter(query) =>
                query.projection.iter().map(|p| r.plan_term(None, query, &p.expression, true).ok())
                    .collect::<Option<_>>().unwrap_or_default(),
            _ => vec![],
        };
        let independent = independent::Terms::capture(r, q);
        let using = match q.sources.single_root() {
            Some(query::Source::Join { kind: JoinKind::Full, keys, .. })
                if q.sources.nodes.iter().all(|(_, src)| match src {
                    query::Source::Table(_) => true,
                    query::Source::Join { kind: JoinKind::Full, keys: other, .. } =>
                        keys.iter().map(|k| &k.name).eq(other.iter().map(|k| &k.name)),
                    _ => false,
                }) =>
                keys.iter().map(|k| std::str::from_utf8(&k.name).ok().map(|s| quote(s.to_owned())))
                    .collect::<Option<_>>()?,
            _ => vec![],
        };
        Some(Self {
            using,
            ranges,
            targets,
            having: q.having.iter().map(|p| r.expanded_plan_term(q, &Expr::Predicate(Box::new(p.clone())), true).ok()).collect::<Option<_>>().unwrap_or_default(),
            independent,
            empty_fields,
        })
    }
    fn empty_build(&self, access: &Access<'_>, join: &Node) -> Option<Vec<String>> {
        let Node::Join {
            outer, inner: Inner::Query(plan),
            method: JoinMethod::HashPairs { keys, build_left: false, .. }, condition: c
        } = join else { return None };
        if self.empty_fields.is_empty() || c.lateral || !c.predicates.is_empty()
            || !c.on_probes.is_empty() || c.left_nulls.is_some()
            || !matches!(c.output, JoinOutput::PreserveLeft { .. }) {
            return None;
        }
        let (l, _) = keys.first()?;
        let (empty, rest) = self.ranges.split_first()?;
        let build = empty::Labels::scan(&empty.alias, &plan.root)?;

        let Node::Append { children } = outer.as_ref() else { return None };
        let (probe, a) = match rest {
            [range] => leaf(access, range, 0, outer, l.0)?,
            [right, tail] => {
                let sources = [tail, right].map(|t| Range { schema: t.schema.clone(), alias: t.alias.clone() });
                let mut lines = vec!["Append".into()];
                for (i, branch) in children.iter().enumerate() {
                    child(&mut lines, subtree(access, &sources, i + 1, branch)?);
                }
                (lines, prefix_key(access, &sources, 0, children.first()?, l.0)?)
            }
            _ => return None,
        };
        let mut tests = vec![];
        for (l,r) in keys {
            let x = if let [range] = rest {
                let label = leaf(access, range, 0, outer, l.0)?.1;
                levels::key(access, outer, l.0, label)?
            } else if keys.len()==1 { a.clone() } else { return None };
            let label = self.empty_fields.get(r.0)?;
            let y = if plan.output.columns().get(r.0)?.sql_type.oid()==sql_types::Oid::VARCHAR {
                format!("({label})::text")
            } else { label.clone() };
            tests.push(format!("({x} = {y})"));
        }
        let mut lines = vec!["Hash Left Join".into(), format!("  Hash Cond: {}",conjunction(&tests))];
        child(&mut lines, probe);
        let mut hash = vec!["Hash".into()];
        child(&mut hash, build);
        child(&mut lines, hash);
        Some(lines)
    }

    pub(in crate::session::explain) fn render(
        self,
        access: &Access<'_>,
        root: &Node,
    ) -> Option<Vec<String>> {
        if let Node::Limit { input, .. } = project(root) {
            if let Some(rows) = star::limited(access, &self.ranges, project(input)) {
                let mut lines = vec!["Limit".into()];
                child(&mut lines, rows);
                return Some(lines);
            }
        }
        if let Some(lines)=pruned::render(access,&self,project(root)){return Some(lines)}
        if let Some(lines) = grouped::local::render(access, &self, project(root)) {
            return Some(lines);
        }
        if let Some(lines)=grouped::hashed(access,&self.ranges,project(root)){return Some(lines)}
        if let Some(lines)=grouped::joined(access,&self.ranges,project(root)){return Some(lines)}
        if let Some(lines) = record::render(access,&self.ranges,project(root)){return Some(lines)}
        if let Some(lines) = merge::incremental(access,&self.ranges,project(root)){return Some(lines)}
        if let Some(lines) = driver::render(access, &self.ranges, project(root)) {
            return Some(lines);
        }
        if let Some(lines) = ordered_key::render(access, &self.ranges, project(root)) {
            return Some(lines);
        }
        if !self.using.is_empty() {
            if let Some(lines) = grouped::render(access, &self.ranges, &self.using, project(root)) {
                return Some(lines);
            }
        }
        let original = root;
        let (root, aggregate) = match project(root) {
            Node::Aggregate { input, keys, .. } if keys.is_empty() => (input.as_ref(), true),
            node => (node, false),
        };
        let (node, sort) = match root {
            Node::Sort {
                input,
                keys,
                presorted: 0,
                ..
            } => (
                input.as_ref(),
                Some(ordered::Labels::keys(&self.targets, keys).or_else(|| {
                    // Deferred record construction leaves the sort inputs
                    // in hidden columns of the projection below the sort.
                    let (
                        Node::Join {
                            outer,
                            inner: Inner::Query(inner),
                            method: JoinMethod::HashPairs { widths, .. },
                            ..
                        },
                        items,
                    ) = singleton::items(input)?
                    else {
                        return None;
                    };
                    let [a, b] = self.ranges.as_slice() else {
                        return None;
                    };
                    let mut names = vec![String::new(); items.len()];
                    for key in keys {
                        let ProjectionItem::Forward(slot) = items.get(key.slot.0)? else {
                            return None;
                        };
                        names[key.slot.0] = if slot.0 < widths.0 {
                            leaf(access, a, 0, outer, slot.0)?.1
                        } else {
                            leaf(access, b, 0, &inner.root, slot.0 - widths.0)?.1
                        };
                    }
                    ordered::Labels::keys(&names, keys)
                })?),
            ),
            _ => (root, None),
        };
        let (children, first) = match project(node) {
            Node::Append { children } => (children.as_slice(), 1),
            join @ (Node::Join { .. } | Node::Filter { .. }) => (std::slice::from_ref(join), 0),
            _ => return None,
        };
        let mut append = vec!["Append".to_string()];
        let mut numbers = [1,1];
        let ranks = levels::ranks(access, children);
        let stars = if first==1 {star::render(access,&self.ranges,children)} else {None};
        for (i, join) in children.iter().enumerate() {
            if let Some(ranks) = &ranks { numbers = ranks[i]; }
            let lines = stars.as_ref().map(|s|s[i].clone())
                .or_else(|| self.independent.as_ref().and_then(|terms| terms.render(access, &self.ranges, join)))
                .or_else(|| self.empty_build(access, join))
                .or_else(|| (first == 0).then(|| global::render(access, &self.ranges,
                    if aggregate || sort.is_some() { node } else { original })).flatten())
                .or_else(|| (first == 0).then(|| levels::global(access,&self.ranges,join)).flatten())
                .or_else(|| (first == 1).then(|| levels::render(access,&self.ranges,join,i+first,&mut numbers)).flatten())
                .or_else(|| full_chain::render(access, &self.ranges, &self.using, i + first, join))
                .or_else(|| subtree(access, &self.ranges, i + first, join))?;
            if first == 0 {
                append = lines;
            } else {
                child(&mut append, lines);
            }
        }
        if aggregate {
            let mut lines = vec!["Aggregate".into()];
            child(&mut lines, append);
            append = lines;
        }
        if let Some(keys) = sort {
            let mut lines = vec!["Sort".into(), format!("  Sort Key: {keys}")];
            child(&mut lines, append);
            Some(lines)
        } else {
            Some(append)
        }
    }
}

// A projected constant is null-extended with the rest of its input.
fn output_term(
    access: &Access<'_>,
    ranges: &[Range],
    number: usize,
    node: &Node,
    slot: usize,
) -> Option<String> {
    if let Some((input, items)) = singleton::items(node) {
        match items.get(slot)? {
            ProjectionItem::Constant(c) => return Some(format!("({})", c.as_i64().ok()??)),
            ProjectionItem::Forward(i) => return output_term(access, ranges, number, input, i.0),
            _ => {}
        }
    }
    let (last, prefix) = ranges.split_last()?;
    if prefix.is_empty() {
        if let Node::Append { children } = node {
            // The children share a projection; the parent alias is
            // unnumbered when the join operates on the whole append.
            return output_term(access,ranges,0,children.first()?,slot);
        }
        return Some(leaf(access,last,number,node,slot)?.1);
    }
    let Node::Join { outer, inner: Inner::Query(inner),
        method: JoinMethod::HashPairs { widths: (w,_), .. }, .. } = node else { return None };
    if slot < *w {
        output_term(access,prefix,number,outer,slot)
    } else {
        output_term(access,std::slice::from_ref(last),number,&inner.root,slot-w)
    }
}

fn prefix_key(
    access: &Access<'_>,
    ranges: &[Range],
    number: usize,
    node: &Node,
    slot: usize,
) -> Option<String> {
    let (last, ancestors) = ranges.split_last()?;
    if ancestors.is_empty() {
        return Some(leaf(access, last, number, node, slot)?.1);
    }
    let Node::Join {
        outer,
        inner: Inner::Query(inner),
        method: JoinMethod::HashPairs { widths, .. },
        ..
    } = node
    else {
        return None;
    };
    if slot < widths.0 {
        prefix_key(access, ancestors, number, outer, slot)
    } else {
        Some(leaf(access, last, number, &inner.root, slot - widths.0)?.1)
    }
}

fn subtree(
    access: &Access<'_>,
    ranges: &[Range],
    number: usize,
    join: &Node,
) -> Option<Vec<String>> {
    if let Node::Join { condition, .. } = join {
        if matches!(condition.output, JoinOutput::Semi | JoinOutput::Anti) {
            if condition.lateral { return bitmap::render(access, ranges, number, join); }
            return membership(access, ranges, number, join);
        }
    }
    if ranges.len() == 4 && number == 0 {
        if let Some(lines) = external::render(access, ranges, join) {
            return Some(lines);
        }
    }
    if ranges.len() == 3 {
        if let Some(lines)=merge::preserved(access,ranges,number,join){return Some(lines)}
        let lines = match join {
            Node::Projection { .. } => nested::render(access, ranges, number, project(join)),
            Node::Filter { .. } => nested::associate::render(access, ranges, number, join),
            _ => None,
        };
        if lines.is_some() {
            return lines;
        }
    }
    if let Some((outer, inner, c)) = singleton::nested(join) {
        if c.lateral
            && matches!(c.output, JoinOutput::PreserveLeft { .. })
            && c.predicates.len() == 1
        {
            return lookup_chain(access, ranges, number, outer, inner);
        }
        if c.lateral && c.predicates.is_empty() && c.output == JoinOutput::Matches {
            return lateral_scan(access, ranges, number, outer, inner);
        }
    }
    if let Node::IndexNestedLoopJoin(j) = project(join) {
        if ranges.len() == 3 {
            return chain::render(access, ranges, number, j);
        }
        let [left, right] = ranges else { return None };
        let inner = j.condition.output == JoinOutput::Matches;
        if !inner && (!matches!(j.condition.output, JoinOutput::PreserveLeft { .. })
            || !j.condition.predicates.is_empty()) || j.suffix.is_some()
        {
            return None;
        }
        let (driver, target) = if matches!(join, Node::Projection { .. }) {
            (right, left)
        } else {
            (left, right)
        };
        let (outer, value) = leaf(access, driver, number, &j.outer, j.outer_slot.0)?;
        let target = Range {
            schema: target.schema.clone(),
            alias: if number == 0 {
                target.alias.clone()
            } else {
                format!("{}_{number}", target.alias)
            },
        };
        let binding = access.binding(&j.inner.table).ok()?;
        let (_, scan) = binding.leaves().next()?;
        let index = scan.indexes().iter().find(|i| i.oid == j.inner.index)?;
        let name = quote(String::from_utf8(index.name.clone()).ok()?);
        let table = target.relation(access, &j.inner.table, false)?;
        let key = access
            .resolver()
            .ok()?
            .index_definition(index.oid, 1, true)
            .ok()??;
        let mut path = vec![
            format!("Index Scan using {name} on {table}"),
            format!("  Index Cond: ({key} = {value})"),
        ];
        let title = if inner {
            let filter = probe::filter(access, j, driver, number)?;
            path.push(format!("  Filter: {filter}"));
            "Nested Loop"
        } else {
            "Nested Loop Left Join"
        };
        let mut lines = vec![title.into()];
        child(&mut lines, outer);
        child(&mut lines, path);
        return Some(lines);
    }
    let (join, post) = match join {
        Node::Filter { input, predicates } => (input.as_ref(), predicates.as_slice()),
        n => (n, &[][..]),
    };
    let (last, ancestors) = ranges.split_last()?;
    let join = project(join);
    let Node::Join {
        outer,
        inner: Inner::Query(inner),
        method:
            JoinMethod::HashPairs {
                keys,
                build_left,
                widths,
            },
        condition,
    } = join
    else {
        return None;
    };
    if condition.lateral || !condition.on_probes.is_empty() {
        return None;
    }
    if keys.len() > 1 && ancestors.len()==1 && post.is_empty() && condition.predicates.is_empty() {
        let name=match (condition.output,condition.left_nulls) {
            (JoinOutput::Matches,None)=>"Hash Join",
            (JoinOutput::PreserveLeft{..},Some(_))=>"Hash Full Join",
            _=>return None
        };
        let mut clauses=vec![];
        let mut scans=None;
        for (x,y) in keys {
            let left=leaf(access,&ancestors[0],number,outer,x.0)?;
            let right=leaf(access,last,number,&inner.root,y.0)?;
            let ((probe,l),(build,r))=if *build_left{(right,left)}else{(left,right)};
            clauses.push(format!("({l} = {r})"));
            scans=Some((probe,build));
        }
        let (probe,build)=scans?;
        let mut lines=vec![name.into(),format!("  Hash Cond: {}",conjunction(&clauses))];
        child(&mut lines,probe);
        let mut hash=vec!["Hash".into()];
        child(&mut hash,build);
        child(&mut lines,hash);
        return Some(lines)
    }
    let [(l, r)] = keys.as_slice() else {
        return None;
    };
    for test in &condition.predicates {
        let Kind::Call {
            function,
            arguments,
            ..
        } = test.kind()
        else {
            return None;
        };
        let [a, b] = arguments.as_ref() else {
            return None;
        };
        let pair = (a.input_slot()?.0, b.input_slot()?.0);
        if function.comparison() != Some(query::Comparison::Eq)
            || ![(l.0, widths.0 + r.0), (widths.0 + r.0, l.0)].contains(&pair)
        {
            return None;
        }
    }
    let left = if ancestors.len() == 1 {
        leaf(access, &ancestors[0], number, outer, l.0)?
    } else {
        let lines = subtree(access, ancestors, number, outer)?;
        let key = prefix_key(access, ancestors, number, outer, l.0)?;
        (lines, key)
    };
    let mut right = leaf(access, last, number, &inner.root, r.0)?;
    let mut left = left;
    if number == 0 && ancestors.len()==1 && matches!(outer.as_ref(),Node::Append{..})
        && matches!(inner.root,Node::Append{..}) {
        left.1=levels::key(access,outer,l.0,left.1)?;
        right.1=levels::key(access,&inner.root,r.0,right.1)?;
    }
    let ((probe, a), (build, b)) = if *build_left {
        (right, left)
    } else {
        (left, right)
    };
    let name =
        match (condition.output, condition.left_nulls, *build_left) {
            (JoinOutput::Matches, None, _) => "Hash Join",
            (JoinOutput::PreserveLeft { .. }, Some(_), _) => "Hash Full Join",
            (JoinOutput::PreserveLeft { .. }, None, false)
            | (JoinOutput::Matches, Some(_), true) => "Hash Left Join",
            (JoinOutput::PreserveLeft { .. }, None, true)
            | (JoinOutput::Matches, Some(_), false) => "Hash Right Join",
            _ => return None,
        };
    let mut hash = vec!["Hash".into()];
    child(&mut hash, build);
    let mut lines = vec![name.into(), format!("  Hash Cond: ({a} = {b})")];
    if !post.is_empty() {
        let term = |slot| output_term(access, ranges, number, join, slot);
        let tests = post
            .iter()
            .map(|p| predicate(p, &term))
            .collect::<Option<Vec<_>>>()?;
        lines.push(format!("  Filter: {}", conjunction(&tests)));
    }
    child(&mut lines, probe);
    child(&mut lines, hash);

    Some(lines)
}

fn predicate(
    expr: &scalar::PhysicalExpr,
    term: &impl Fn(usize) -> Option<String>,
) -> Option<String> {
    if let Some(slot) = expr.input_slot() {
        return term(slot.0);
    }
    match expr.kind() {
        Kind::BinaryCast { input } if expr.result_type().oid()==sql_types::Oid::TEXT =>
            predicate(input,term),
        Kind::FirstNonNull { inputs, .. } => {
            let args = inputs.iter().map(|arg| predicate(arg, term)).collect::<Option<Vec<_>>>()?;
            Some(format!("COALESCE({})", args.join(", ")))
        }
        Kind::NativeCompare(op,_,a,b) =>
            Some(format!("({} {} {})", predicate(a,term)?,op.symbol(),predicate(b,term)?)),
        Kind::Or(args) | Kind::And(args) => {
            let op = if matches!(expr.kind(), Kind::Or(_)) {
                " OR "
            } else {
                " AND "
            };
            let parts = args
                .iter()
                .map(|p| predicate(p, term))
                .collect::<Option<Vec<_>>>()?;
            Some(format!("({})", parts.join(op)))
        }
        Kind::Call {
            function,
            arguments,
            ..
        } => {
            let [a, b] = arguments.as_ref() else {
                return None;
            };
            if function.comparison().is_none() {
                return ordered_key::calculation(expr, term);
            }
            Some(format!(
                "({} {} {})",
                predicate(a, term)?,
                function.comparison()?.symbol(),
                predicate(b, term)?
            ))
        }
        Kind::Constant(v) => Some(v.as_i64().ok()??.to_string()),
        _ => None,
    }
}

fn membership(
    access: &Access<'_>,
    ranges: &[Range],
    number: usize,
    node: &Node,
) -> Option<Vec<String>> {
    let (b, prefix) = ranges.split_last()?;
    let Node::Join {
        outer,
        inner: Inner::Query(inner),
        condition,
        method,
    } = node
    else {
        return None;
    };
    if condition.lateral || !condition.on_probes.is_empty() {
        return None;
    }
    let [test] = condition.predicates.as_slice() else {
        return None;
    };
    let (x, y) = match test.kind() {
        Kind::Call {
            function,
            arguments,
            ..
        } if function.comparison() == Some(query::Comparison::Eq) => {
            let [x, y] = arguments.as_ref() else {
                return None;
            };
            (x.input_slot()?.0, y.input_slot()?.0)
        }
        Kind::NativeCompare(query::Comparison::Eq, _, x, y) => {
            (x.input_slot()?.0, y.input_slot()?.0)
        }
        _ => return None,
    };
    let scan = match outer.as_ref() {
        Node::Filter { input, .. } => input.as_ref(),
        n => n,
    };
    let width = match scan {
        Node::Scan { table, .. } => scan_width(&access.resolve(table).ok()?),
        Node::Join { method: JoinMethod::HashPairs { widths: (a,b), .. }, .. } => a+b,
        _ => return None,
    };
    let (l, r) = (x.min(y), x.max(y).checked_sub(width)?);
    let (left, probe) = if let [a] = prefix {
        leaf(access, a, number, outer, l)?
    } else {
        (subtree(access, prefix, number, outer)?, prefix_key(access, prefix, number, outer, l)?)
    };
    let (right, build) = leaf(access, b, number, &inner.root, r)?;
    let kind = if matches!(condition.output, JoinOutput::Semi) {
        "Semi"
    } else {
        "Anti"
    };
    let (algorithm, qual, buffer) = match method {
        JoinMethod::Hash { outer, inner } if matches!(outer.as_slice(),[key] if key.0==l && inner.0==r) => {
            ("Hash", "Hash Cond", "Hash")
        }
        JoinMethod::NestedLoop { probe: None } if condition.reuse == InnerReuse::Materialize => {
            ("Nested Loop", "Join Filter", "Materialize")
        }
        _ => return None,
    };
    let mut lines = vec![
        format!("{algorithm} {kind} Join"),
        format!("  {qual}: ({probe} = {build})"),
    ];
    child(&mut lines, left);
    let mut buffered = vec![buffer.into()];
    child(&mut buffered, right);
    child(&mut lines, buffered);
    Some(lines)
}

fn lateral_scan(
    access: &Access<'_>,
    ranges: &[Range],
    number: usize,
    outer: &Node,
    inner: &Node,
) -> Option<Vec<String>> {
    let [a, b] = ranges else { return None };
    let Node::Filter { input, predicates } = project(inner) else {
        return None;
    };
    let test = predicates.first()?;
    let Node::BindOuter { input } = input.as_ref() else {
        return None;
    };
    let Node::Scan { table: driver, .. } = outer else {
        return None;
    };
    let relation = access.resolve(driver).ok()?;
    let width = scan_width(&relation);
    let field = |i| Some(leaf(access, a, number, outer, i)?.1);
    let parameter = |e: &scalar::PhysicalExpr| {
        let mut fields = Vec::new();
        e.visit_inputs(&mut |slot| fields.push(slot.0));
        let [i] = fields.as_slice() else { return None };
        field(*i)
    };
    let range = Range {
        schema: b.schema.clone(),
        alias: format!("{}_{number}", b.alias),
    };
    let driver=levels::Driver{range:a,node:outer,number,width};
    let restrictions=|scan:&Node|driver.restrictions(access,scan,predicates);
    let scan = if let Node::Scan {
        table,
        access:
            plan::ScanAccess::Secondary {
                index,
                key:
                    plan::IndexSearch::Outer {
                        slot,
                        position: 0,
                        covered,
                    },
            },
    } = input.as_ref()
    {
        if predicates.len()!=1 {return None}
        let binding = access.binding(table).ok()?;
        let (_, child) = binding.leaves().next()?;
        let idx = child.indexes().iter().find(|i| i.oid == *index)?;
        let name = quote(String::from_utf8(idx.name.clone()).ok()?);
        let key = access
            .resolver()
            .ok()?
            .index_definition(*index, 1, true)
            .ok()??;
        let mode = if *covered {
            "Index Only Scan"
        } else {
            "Index Scan"
        };
        let mut lines = vec![
            format!(
                "{mode} using {name} on {}",
                range.relation(access, table, false)?
            ),
            format!("  Index Cond: ({key} = {})", field(slot.0)?),
        ];
        let term = |i| {
            if i < width {
                field(i)
            } else {
                ordered::input_name(access, input, i - width)
            }
        };
        let filter = if *covered {
            let Kind::Call {
                arguments,
                function,
                ..
            } = test.kind()
            else {
                return None;
            };
            let [l, r] = arguments.as_ref() else {
                return None;
            };
            if function.comparison() != Some(query::Comparison::Eq) {
                return None;
            }
            let (l, r) = (l.input_slot()?.0, r.input_slot()?.0);
            format!("({key} = {})", field(l.min(r))?)
        } else {
            predicate(test, &term)?
        };
        lines.push(format!("  Filter: {filter}"));
        lines
    } else if let Node::Scan { .. } = input.as_ref() {
        vec![range.path(access,input,false)?,format!("  Filter: {}",restrictions(input)?)]
    } else {
        let Node::Sample {
            percent,
            seed: Some(seed),
            block,
            input,
            ..
        } = input.as_ref()
        else {
            return None;
        };
        let Node::Scan { table, .. } = input.as_ref() else {
            return None;
        };
        let method = if *block { "system" } else { "bernoulli" };
        let text = restrictions(input)?;
        vec![
            format!("Sample Scan on {}", range.relation(access, table, false)?),
            format!(
                "  Sampling: {method} ({}) REPEATABLE ({})",
                parameter(percent)?,
                parameter(seed)?
            ),
            format!("  Filter: {text}"),
        ]
    };
    Some(scope::join(
        "Nested Loop",
        None,
        leaf(access, a, number, outer, 0)?.0,
        scan,
    ))
}

fn scan_width(relation: &catalog::Relation) -> usize {
    // The correlation expression uses the complete outer row including
    // tableoid, xmin, the optional ctid and temporary command IDs.
    let tid = crate::rows::has_heap_locator(relation);
    relation.codec().layout().len()
        + 2
        + usize::from(tid)
        + 2 * usize::from(tid && relation.is_temporary())
}

fn lookup_chain(
    access: &Access<'_>,
    ranges: &[Range],
    number: usize,
    outer: &Node,
    inner: &Node,
) -> Option<Vec<String>> {
    let [driver, a, b] = ranges else { return None };
    let Node::BindOuter { input } = project(inner) else {
        return None;
    };
    let Node::IndexNestedLoopJoin(pair) = input.as_ref() else {
        return None;
    };
    let Node::Scan {
        table,
        access:
            plan::ScanAccess::Secondary {
                index,
                key:
                    plan::IndexSearch::Outer {
                        slot,
                        position: 0,
                        covered,
                    },
            },
    } = pair.outer.as_ref()
    else {
        return None;
    };
    let (left, probe) = leaf(access, driver, number, outer, slot.0)?;
    let lookup = |base: &Range,
                  table: &super::super::BindingId,
                  index: sql_types::Oid,
                  covered: bool,
                  value: String| {
        let range = Range {
            schema: base.schema.clone(),
            alias: format!("{}_{number}", base.alias),
        };
        let binding = access.binding(table).ok()?;
        let (_, child) = binding.leaves().next()?;
        let idx = child.indexes().iter().find(|i| i.oid == index)?;
        let name = quote(String::from_utf8(idx.name.clone()).ok()?);
        let key = access
            .resolver()
            .ok()?
            .index_definition(index, 1, true)
            .ok()??;
        let mode = if covered {
            "Index Only Scan"
        } else {
            "Index Scan"
        };
        let lines = vec![
            format!(
                "{mode} using {name} on {}",
                range.relation(access, table, false)?
            ),
            format!("  Index Cond: ({key} = {value})"),
        ];
        Some((lines, format!("{}.{key}", quote(range.alias))))
    };
    let (first, key) = lookup(a, table, *index, *covered, probe)?;
    let (second, _) = lookup(b, &pair.inner.table, pair.inner.index, false, key)?;
    let local = scope::join("Nested Loop", None, first, second);
    Some(scope::join("Nested Loop Left Join", None, left, local))
}
