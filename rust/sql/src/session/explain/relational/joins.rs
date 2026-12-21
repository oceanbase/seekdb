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

//! Bind relation names before planning and match them to the actual join tree.
use super::{
    ordered, plan, Access, Expr, Inner, InnerReuse, Node, Query, Range, RangeTableEntry, Source,
};
use executor::plan::{JoinMethod, JoinOutput, Projection, ProjectionItem};
use query::{ColumnIdentity, ColumnRef, JoinKind, SourceId};

pub(in super::super) struct Labels {
    reverse_points: bool,
    root: Tree,
    targets: Vec<String>,
    filters: Vec<String>,
}

mod points;
pub(super) mod guard;
pub(super) mod witness;
pub(super) mod factored;
pub(super) mod product;
pub(super) mod dimensions;
pub(super) mod constants;
pub(super) mod single_row;
pub(super) mod derived_probe;
pub(super) mod projected;
pub(super) mod aliases;
pub(super) mod nested;
pub(super) mod optional;
pub(super) mod limited;
pub(super) mod pulled;
pub(super) mod restricted;
pub(super) mod merge_key;
pub(super) mod scope;
pub(super) mod local_lateral;
pub(super) mod aggregate_lookup;
pub(super) mod probe_hash;
pub(super) mod semi_filter;
pub(super) mod paired;
pub(super) mod indexed_branch;
pub(super) mod scalar_gate;
pub(super) mod foreign_join;
pub(super) mod anti_probe;
pub(super) mod alternatives;
pub(super) mod partial;
pub(super) mod gates;
pub(super) mod arms;
pub(super) mod injected;
pub(super) mod value_probe;
pub(super) mod rollup;
pub(super) mod sampled;
pub(in crate::session::explain) mod loops;
pub(super) mod filtered_extension;
pub(super) mod projected_key;
pub(super) mod fixed_exists;
pub(super) mod filtered_probe;
pub(super) mod extension;
pub(super) mod series_filter;
pub(super) mod derived_set;
pub(super) mod nullable_any;
pub(super) mod probe_chain;
pub(super) mod seek;
pub(super) mod branch;
pub(super) mod dependent;
pub(super) mod empty;
pub(super) mod preserved;
pub(super) mod disjunction;
pub(super) mod movable;
pub(super) mod coalesced;
pub(super) mod lookup_order;
pub(super) mod post_filter;
pub(super) mod array;
pub(super) mod full_values;
pub(super) mod full_constant;
pub(in crate::session::explain) mod singleton;
pub(super) mod grouped;
pub(super) mod parameterized;
pub(super) mod propagated;
pub(super) mod parameter_gate;
pub(super) mod append_lookup;
pub(super) mod restriction;
pub(super) mod projected_range;
pub(super) mod forward;
pub(super) mod driver_chain;
pub(super) mod filtered_semi;
pub(super) mod forwarded;
pub(super) mod constant_scan;
pub(super) mod unit;
pub(super) mod computed;
pub(super) mod partitioned;
pub(in super::super) mod partition_pairs;
pub(super) mod binary;
pub(super) mod row_any;
pub(super) mod indexed_any;
pub(super) mod qualification;
pub(super) mod append;

enum Tree {
    Singleton,
    Scan(Range),
    Derived(Box<Labels>),
    Equality {
        left: Range,
        right: Range,
        key: String,
        filters: Vec<String>,
    },
    MergedProbe {
        input: Box<Tree>,
        range: Range,
        comparison: String,
    },
    Ordered {
        range: Range,
        targets: Vec<String>,
    },
    Append {
        input: Box<Tree>,
        filters: Vec<String>,
    },
    Join {
        left: Box<Tree>,
        right: Box<Tree>,
        on: Vec<String>,
        unqualified: Option<Vec<String>>,
        equality: Option<Vec<[String; 2]>>,
        hash_clause: Option<(usize, String)>,
    },
}

impl Labels {
    pub(in super::super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
    ) -> Option<Self> {
        if !(2..=128).contains(&q.relations.len())
            || q.grouping.is_some()
            || !q.subqueries.is_empty()
        {
            return None;
        }
        let targets = if q.order.is_empty() {
            Vec::new()
        } else {
            q.projection
                .iter()
                .map(|p| resolver.plan_term(None, q, &p.expression, true).ok())
                .collect::<Option<_>>()?
        };
        if let ([left, right], [_, _]) = (q.relations.as_slice(), q.sources.roots.as_slice()) {
            let mut key = None;
            let mut filters = Vec::new();
            for p in &q.filter {
                if let query::Predicate::Compare {
                    left: a @ Expr::Column(ColumnRef::Column(x)),
                    right: b @ Expr::Column(ColumnRef::Column(y)),
                    operator,
                    ..
                } = p
                {
                    if x.relation != y.relation
                        && codegen::key_comparison(*operator) == Some(query::Comparison::Eq)
                    {
                        let (l, r) = if x.relation.0 == 0 { (a, b) } else { (b, a) };
                        key = Some(format!(
                            "({} = {})",
                            resolver.plan_term(None, q, l, true).ok()?,
                            resolver.plan_term(None, q, r, true).ok()?
                        ));
                        continue;
                    }
                }
                filters.push(
                    resolver
                        .plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), false)
                        .ok()?,
                );
            }
            return Some(Self {
                reverse_points: false,
                root: Tree::Equality {
                    left: Range::new(left)?,
                    right: Range::new(right)?,
                    key: key?,
                    filters,
                },
                targets,
                filters: Vec::new(),
            });
        }
        let mut root = Tree::capture(resolver, q, q.sources.root_id()?)?;
        if q.filter.is_empty() && q.order.is_empty() && root.product() {
            root.name_scans(&mut std::collections::HashSet::new());
        }
        Some(Self {
            reverse_points: points::right_bound(q),
            root,
            filters:q.filter.iter().map(|p|{
                let field=Expr::Predicate(Box::new(p.clone()));
                let first_scan=matches!(p,query::Predicate::Compare{left:Expr::Column(ColumnRef::Column(v)),right,..} if v.relation.0==0 && !right.depends_on_row())
                    && matches!(q.sources.single_root(),Some(Source::Join{kind:JoinKind::Inner,..}));
                let first_scan = first_scan || matches!(p,query::Predicate::NullTest{
                    operand:Expr::Column(ColumnRef::Column(v)),negated:true} if v.relation.0==0)
                    && matches!(q.sources.single_root(),Some(Source::Join{kind:JoinKind::Left,..}));
                if p.any_child(|e| matches!(e, Expr::Column(ColumnRef::Column(v))
                    if matches!((v.identity,q.relations.get(v.relation.0)),
                        (ColumnIdentity::Output(i),Some(RangeTableEntry::Derived{query,..}))
                            if query.relations.len()==1 && query.grouping.is_none()
                                && query.set.is_none() && query.limit.is_none()
                                && matches!(query.projection.get(i.0).map(|p|&p.expression),
                                    Some(Expr::SignedInteger{..}))))) {
                    resolver.expanded_plan_term(q, &field, true).ok()
                } else {term(resolver,q,&field,!first_scan)}
            }).collect::<Option<_>>()?,
            targets,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, root: &Node) -> Option<Vec<String>> {
        let mut node = project(root);
        let mut lines = Vec::new();
        if let Node::Sort {
            input,
            keys,
            presorted: 0,
            ..
        } = node
        {
            lines.push("Sort".into());
            lines.push(format!(
                "  Sort Key: {}",
                ordered::Labels::keys(&self.targets, keys)?
            ));
            node = project(input);
        }
        if let Node::Aggregate {
            input,
            keys,
            hashed: false,
            ..
        } = node
        {
            if !keys.is_empty() || !lines.is_empty() {
                return None;
            }
            lines.push("Aggregate".into());
            node = project(input);
        }
        if self.filters.is_empty() {
            if let Some(rows) = points::parameterized(access, &self.root, node) {
                if lines.is_empty() { return Some(rows); }
                child(&mut lines, rows);
                return Some(lines);
            }
        }
        if let Some(lines) = points::render(access, &self.root, node, self.reverse_points) {
            return Some(lines);
        }
        let mut filters = self.filters;
        let rows = self.root.render(access, node, &mut filters)?;
        if !filters.is_empty() {
            return None;
        }
        if lines.is_empty() {
            return Some(rows);
        }
        child(&mut lines, rows);
        Some(lines)
    }
}

fn restricted_driver(mut node: &Node, count: usize) -> bool {
    while let Node::Join { outer, condition, .. } = node {
        if condition.left_nulls.is_some() || !matches!(condition.output, JoinOutput::PreserveLeft { .. }) {
            return false;
        }
        node = outer;
    }
    matches!(node, Node::Filter { predicates, input }
        if predicates.len() == count && matches!(**input, Node::Scan { .. }))
}

fn project(mut n: &Node) -> &Node {
    while let Node::Projection { input, .. } = n {
        n = input;
    }
    n
}

pub(in super::super) struct Exclusion {
    outer: Range,
    inner: Tree,
    keys: [String; 2],
}

impl Exclusion {
    pub(super) fn capture(resolver:catalog::Resolver<'_, '_>, q:&Query<'_>) -> Option<Self> {
        let [query::Predicate::Exists {negated:true,..}]=q.filter.as_slice() else {return None};
        let [sub]=q.subqueries.as_slice() else {return None};
        let [table]=q.relations.as_slice() else {return None};
        if sub.relations.len()<2 {return None;}
        let [query::Predicate::Compare{left,right,operator,..}]=sub.filter.as_slice() else {return None};
        if codegen::key_comparison(*operator)!=Some(query::Comparison::Eq) {return None;}
        let (probe,key)=match (left,right) {
            (Expr::OuterColumn{levels:1,value},e@Expr::Column(_)) |
            (e@Expr::Column(_),Expr::OuterColumn{levels:1,value}) => (value,e),
            _=>return None,
        };
        Some(Self {
            outer:Range::new(table)?,
            inner:Tree::capture(resolver,sub,sub.sources.root_id()?)?,
            keys:[term(resolver,q,&Expr::Column(probe.clone()),true)?,term(resolver,sub,key,true)?],
        })
    }

    pub(super) fn render(self,access:&Access<'_>,node:&Node)->Option<Vec<String>> {
        let Node::Join{outer,inner:Inner::Query(plan),method:JoinMethod::Merge{keys},condition}=node else {return None};
        if keys.len()!=1 || condition.output!=JoinOutput::Anti || condition.predicates.len()!=1 {return None}
        let lhs=vec![self.outer.path(access,outer,false)?];
        let rhs=self.inner.render(access,project(&plan.root),&mut Vec::new())?;
        let [a,b]=self.keys;
        let mut lines=vec!["Merge Anti Join".into(),format!("  Merge Cond: ({a} = {b})")];
        child(&mut lines,sorted(lhs,&a));
        child(&mut lines,sorted(rhs,&b));
        Some(lines)
    }
}

fn sorted(rows:Vec<String>, key:&str) -> Vec<String> {
    let mut lines = vec!["Sort".into(), format!("  Sort Key: {key}")];
    child(&mut lines,rows);
    lines
}

pub(super) fn child(lines: &mut Vec<String>, subtree: Vec<String>) {
    for (i, line) in subtree.into_iter().enumerate() {
        let prefix = if i == 0 { "  ->  " } else { "      " };
        lines.push(format!("{prefix}{line}"));
    }
}

impl Tree {
    // Pulled-up subqueries can bring duplicate range names into one
    // product. With no displayed predicates these names are scan-local.
    fn product(&self) -> bool {
        match self {
            Self::Scan(_) => true,
            Self::Join { left, right, on, .. } =>
                (on.is_empty() || on == &["true"]) && left.product() && right.product(),
            _ => false,
        }
    }

    fn name_scans(&mut self, used: &mut std::collections::HashSet<String>) {
        match self {
            Self::Join { left, right, .. } => {
                left.name_scans(used);
                right.name_scans(used);
            }
            Self::Scan(range) => {
                let base = range.alias.clone();
                let mut i = 0;
                while !used.insert(range.alias.clone()) {
                    i += 1;
                    range.alias = format!("{base}_{i}");
                }
            }
            _ => {}
        }
    }

    fn capture(resolver: catalog::Resolver<'_, '_>, q: &Query<'_>, id: SourceId) -> Option<Self> {
        Self::scoped(resolver, None, q, id)
    }

    fn scoped(resolver: catalog::Resolver<'_, '_>, parent: Option<&Query<'_>>, q: &Query<'_>, id: SourceId) -> Option<Self> {
        let (left, right, kind, conditions) = match q.sources.get(id)? {
            Source::Table(i) => {
                let entry = q.relations.get(i.0)?;
                if matches!(entry,RangeTableEntry::Values{..})
                    || matches!(entry,RangeTableEntry::Derived{query,lateral:false,..}
                        if query.relations.is_empty() && query.filter.is_empty() && query.grouping.is_none())
                {
                    return Some(Self::Singleton);
                }
                if let RangeTableEntry::Derived {
                    query,
                    lateral: false,
                    ..
                } = entry
                {
                    if query.grouping.is_some() || query.limit.is_some() {
                        return None;
                    }
                    if !query.filter.is_empty() {
                        if let [base @ RangeTableEntry::Table(_)] = query.relations.as_slice() {
                            let filters = query.filter.iter().map(|p|resolver.plan_term(None,query,
                                &Expr::Predicate(Box::new(p.clone())),false).ok()).collect::<Option<_>>()?;
                            return Some(Self::Derived(Box::new(Labels{
                                reverse_points:false, root:Self::Scan(Range::new(base)?),targets:Vec::new(),filters,
                            })));
                        }
                        return Some(Self::Derived(Box::new(Labels::capture(resolver, query)?)));
                    }
                    if !query.order.is_empty() {
                        let [entry] = query.relations.as_slice() else {
                            return None;
                        };
                        let targets = query
                            .projection
                            .iter()
                            .map(|p| resolver.plan_term(None, query, &p.expression, true).ok())
                            .collect::<Option<_>>()?;
                        return Some(Self::Ordered {
                            range: Range::new(entry)?,
                            targets,
                        });
                    }
                    let (first, rest) = query.sources.roots.split_first()?;
                    let mut tree = Self::capture(resolver, query, *first)?;
                    for &id in rest {
                        tree = Self::Join {
                            left: Box::new(tree),
                            right: Box::new(Self::capture(resolver, query, id)?),
                            on: Vec::new(),
                            unqualified: None,
                            equality: None,
                            hash_clause: None,
                        };
                    }
                    return Some(tree);
                }
                return Some(Self::Scan(Range::new(entry)?));
            }
            Source::Join {
                left,
                right,
                kind,
                conditions,
                ..
            } => (*left, *right, *kind, conditions),
        };
        let input = Box::new(Self::scoped(resolver, parent, q, left)?);
        if let (JoinKind::Inner, Source::Table(r), [query::Predicate::Compare { left: a, right: b, operator, .. }])
            = (kind, q.sources.get(right)?, conditions.as_slice())
        {
            if let Some((index, field)) = match (a,b) {
                (Expr::Column(ColumnRef::Coalesced { index,.. }), col @ Expr::Column(ColumnRef::Column(v))) |
                (col @ Expr::Column(ColumnRef::Column(v)), Expr::Column(ColumnRef::Coalesced { index,.. }))
                    if v.relation == *r && codegen::key_comparison(*operator) == Some(query::Comparison::Eq)
                        => Some((*index, col)),
                _ => None,
            } {
                if let Source::Join { kind: JoinKind::Full, keys, .. } = q.sources.get(left)? {
                    let key = keys.iter().filter_map(|key| key.coalesced.as_ref()).find(|key| key.index == index)?;
                    let first = resolver.expanded_plan_term(q, &Expr::Column(key.left.clone()), true).ok()?;
                    let second = resolver.expanded_plan_term(q, &Expr::Column(key.right.clone()), true).ok()?;
                    let column = resolver.plan_term(None, q, field, false).ok()?;
                    return Some(Self::MergedProbe {
                        input,
                        range: Range::new(q.relations.get(r.0)?)?,
                        comparison: format!("({column} = COALESCE({first}, {second}))"),
                    });
                }
            }
        }
        if let Source::Table(r) = q.sources.get(right)? {
            if let RangeTableEntry::Derived {
                query,
                lateral: false,
                ..
            } = q.relations.get(r.0)?
            {
                if kind == JoinKind::Inner && query.relations.is_empty() && query.filter.is_empty()
                {
                    let filters = conditions
                        .iter()
                        .map(|p| {
                            let mut p = p.clone();
                            p.for_each_child_mut(|e| {
                                if let Expr::Column(ColumnRef::Column(var)) = e {
                                    if let ColumnIdentity::Output(i) = var.identity {
                                        if var.relation == *r {
                                            if let Some(t) = query.projection.get(i.0) {
                                                *e = t.expression.clone();
                                            }
                                        }
                                    }
                                }
                            });
                            resolver
                                .plan_term(None, q, &Expr::Predicate(Box::new(p)), false)
                                .ok()
                        })
                        .collect::<Option<_>>()?;
                    return Some(Self::Append { input, filters });
                }
            }
        }
        let unconditional = kind == JoinKind::Left && matches!(conditions.as_slice(),
            [query::Predicate::Truth(Expr::Boolean(true))])
            && matches!(q.sources.get(right)?,Source::Table(i)
                if matches!(q.relations.get(i.0),Some(RangeTableEntry::Table(_))));
        let on = conditions
            .iter()
            .filter(|_| !unconditional)
            .map(|p| {
                let test = Expr::Predicate(Box::new(p.clone()));
                if parent.is_none() && q.relations.iter().any(|e| matches!(e,
                    RangeTableEntry::Derived{query,lateral:false,..} if (query.relations.len()==1
                        || query.relations.len()==2 && matches!(query.sources.single_root(),
                            Some(Source::Join {kind: JoinKind::Left, ..})))
                    && !query.filter.is_empty() && query.grouping.is_none() && query.limit.is_none()
                    && query.projection.iter().all(|t|matches!(t.expression,Expr::Column(_))))) {
                    return resolver.expanded_plan_term(q,&test,true).ok()
                }
                resolver.plan_term(parent, q, &test, true).ok()
            })
            .collect::<Option<_>>()?;
        let computed_full = kind == JoinKind::Full && [left, right].iter().all(|id|
            matches!(q.sources.get(*id),Some(Source::Table(i)) if matches!(q.relations.get(i.0),
                Some(RangeTableEntry::Derived {query,..}) if query.order.is_empty() && query.limit.is_none()
                    && query.projection.iter().any(|p| !matches!(p.expression, Expr::Column(_))))));
        let equality = conditions
            .iter()
            .map(|p| match p {
                query::Predicate::Compare {
                    left: a @ Expr::Column(ColumnRef::Column(x)),
                    right: b @ Expr::Column(ColumnRef::Column(y)),
                    operator,
                    ..
                } if codegen::key_comparison(*operator) == Some(query::Comparison::Eq)
                    && x.relation != y.relation =>
                {
                    let mut pair = if computed_full {
                        [resolver.expanded_plan_term(q, a, true).ok()?, resolver.expanded_plan_term(q, b, true).ok()?]
                    } else {
                        [term(resolver, q, a, true)?, term(resolver, q, b, true)?]
                    };
                    if x.relation.0 > y.relation.0 {
                        pair.swap(0, 1);
                    }
                    Some(pair)
                }
                _ => None,
            })
            .collect();
        let hash_clause = match (kind, q.sources.get(right)?) {
            (JoinKind::Full, Source::Table(r)) => codegen::full_hash_clause(conditions, r.0)
                .and_then(|(i, a, b)| Some((i, format!("({} = {})",
                    term(resolver, q, a, true)?, term(resolver, q, b, true)?)))),
            _ => None,
        };
        Some(Self::Join {
            hash_clause,
            unqualified: conditions
                .iter()
                .map(|p| {
                    resolver
                        .plan_term(None, q, &Expr::Predicate(Box::new(p.clone())), false)
                        .ok()
                })
                .collect(),
            equality,
            left: input,
            right: Box::new(Self::scoped(resolver, parent, q, right)?),
            on,
        })
    }

    fn render(
        self,
        access: &Access<'_>,
        n: &Node,
        filters: &mut Vec<String>,
    ) -> Option<Vec<String>> {
        if matches!(self, Self::Singleton) {
            return matches!(project(n), Node::OneRow).then(||vec!["Result".into()]);
        }
        if let Self::Derived(labels) = self {
            return labels.render(access, n);
        }
        if let Node::Filter { input, predicates } = n {
            if matches!(**input, Node::Join { .. }) && matches!(predicates.as_slice(), [p] if scalar::startup_test(p)) {
                let mut tree = self;
                let Self::Join { on, .. } = &mut tree else { return None };
                if on.len() != 1 { return None; }
                let mut lines = vec!["Result".into(), format!("  One-Time Filter: {}", on.pop()?)];
                child(&mut lines, tree.render(access, input, filters)?);
                return Some(lines);
            }
            if matches!(self, Self::Join { .. }) && matches!(**input, Node::OneRow) {
                return empty::Labels::branch(&self, n);
            }
            if !matches!(self, Self::Append { .. }) {
                if filters.is_empty() || filters.len() != predicates.len() {
                    return None;
                }
                let text = conjunction(&std::mem::take(filters));
                let mut rows = self.render(access, input, filters)?;
                let i = rows
                    .iter()
                    .position(|s| s.starts_with("  ->"))
                    .unwrap_or(rows.len());
                rows.insert(i, format!("  Filter: {text}"));
                return Some(rows);
            }
        }
        match (self, n) {
            (
                Self::MergedProbe {input,range,comparison},
                Node::Join { outer, inner:Inner::Query(plan), condition, method:JoinMethod::NestedLoop { probe: None } }
            ) if condition.lateral && matches!(&plan.root,Node::Scan{access:plan::ScanAccess::Secondary{
                key:plan::IndexSearch::OuterCoalesce(slots),..},..} if slots.len()==2) => {
                let mut lines = vec!["Nested Loop".into()];
                child(&mut lines,input.render(access,outer,filters)?);
                child(&mut lines, vec![range.path(access,&plan.root,false)?,format!("  Index Cond: {comparison}")]);
                Some(lines)
            }
            (
                Self::Equality { left, right, key, filters },
                Node::Join { outer, inner: Inner::Query(rhs), condition, method },
            ) if filters.is_empty() && condition.predicates.len() == 1
                && matches!(condition.output, JoinOutput::Matches)
                && matches!(method, JoinMethod::RecordMerge { .. } | JoinMethod::NestedLoop { probe: None }) =>
            {
                let path = left.path(access, outer, false)?;
                match method {
                    JoinMethod::RecordMerge { .. } => Some(vec![
                        "Merge Join".into(),
                        format!("  Merge Cond: {key}"),
                        format!("  ->  {path}"),
                        "  ->  Materialize".into(),
                        format!("        ->  {}", right.path(access, &rhs.root, false)?),
                    ]),
                    JoinMethod::NestedLoop { .. } if condition.lateral => {
                        let Node::Scan { table, .. } = outer.as_ref() else { return None };
                        let binding = access.binding(table).ok()?;
                        let (probe, cond) = right.parameter_path(access, &rhs.root, &left, &binding.table)?;
                        Some(vec![
                            "Nested Loop".into(),
                            format!("  ->  {path}"),
                            format!("  ->  {probe}"),
                            format!("        Index Cond: {cond}"),
                        ])
                    }
                    _ => None,
                }
            }
            (
                Self::Equality {
                    left,
                    right,
                    key,
                    filters,
                },
                Node::Join {
                    outer,
                    inner: Inner::Query(build),
                    method: JoinMethod::CountedHash { .. },
                    ..
                },
            ) => {
                let mut scan = project(&build.root);
                if let Node::Filter { input, predicates } = scan {
                    if filters.len() != predicates.len() {
                        return None;
                    }
                    scan = input;
                } else if !filters.is_empty() {
                    return None;
                }
                let mut lines = vec![
                    "Hash Join".into(),
                    format!("  Hash Cond: {key}"),
                    format!("  ->  {}", left.path(access, outer, false)?),
                    "  ->  Hash".into(),
                    format!("        ->  {}", right.path(access, scan, false)?),
                ];
                if !filters.is_empty() {
                    lines.push(format!("              Filter: {}", conjunction(&filters)));
                }
                Some(lines)
            }
            (
                Self::Scan(range),
                Node::Sort {
                    keys,
                    input,
                    presorted: 0,
                    ..
                },
            ) => {
                let mut targets = ordered::input_names(access, input, keys)?;
                for t in &mut targets {
                    if !t.is_empty() {
                        *t = format!("{}.{}", super::quote(range.alias.clone()), t);
                    }
                }
                let order = ordered::Labels::keys(&targets, keys)?;
                Some(vec![
                    "Sort".into(),
                    format!("  Sort Key: {order}"),
                    format!("  ->  {}", range.path(access, project(input), false)?),
                ])
            }
            (
                Self::Ordered { range, targets },
                Node::Sort {
                    keys,
                    input,
                    presorted: 0,
                    ..
                },
            ) => {
                let order = ordered::Labels::keys(&targets, keys)?;
                Some(vec![
                    "Sort".into(),
                    format!("  Sort Key: {order}"),
                    format!("  ->  {}", range.path(access, project(input), false)?),
                ])
            }
            (Self::Ordered { range, .. }, node) => {
                Some(vec![range.path(access, project(node), false)?])
            }
            (
                Self::Scan(range), node @ Node::Scan { .. },
            ) => points::bound(access, &range, node)
                .or_else(|| Some(vec![range.path(access, node, false)?])),
            (
                Self::Append { input, filters },
                Node::Filter {
                    input: projection,
                    predicates,
                },
            ) if filters.len() == predicates.len() => {
                let Node::Projection {
                    input: base,
                    expressions: Projection::Expressions { items, .. },
                } = projection.as_ref()
                else {
                    return None;
                };
                if !items
                    .iter()
                    .any(|i| matches!(i, ProjectionItem::Constant(_)))
                {
                    return None;
                }
                let mut lines = input.render(access, base, &mut Vec::new())?;
                lines.insert(1, format!("  Filter: {}", conjunction(&filters)));
                Some(lines)
            }
            (
                Self::Join {
                    left,
                    right,
                    mut on,
                    hash_clause,
                    equality,
                    unqualified,
                },
                Node::Join {
                    outer,
                    inner,
                    method,
                    condition,
                },
            ) if !condition.lateral
                && condition.on_probes.is_empty() =>
            {
                let mut right_filters = Vec::new();
                if on.len() != condition.predicates.len() {
                    let Inner::Query(plan) = inner else { return None };
                    if !condition.predicates.is_empty() {
                        return None;
                    }
                    match project(&plan.root) {
                        Node::Join { condition, .. } if condition.output == JoinOutput::Anti => {
                            right_filters = std::mem::take(&mut on);
                        }
                        branch @ Node::Join { .. }
                            if restricted_driver(branch, on.len()) => {
                            right_filters = unqualified.clone()?;
                            on.clear();
                        }
                        Node::Join { outer, .. } if on.len() == 1 && matches!(&**outer,
                            Node::Scan { access: executor::plan::ScanAccess::Secondary {
                                key: executor::plan::IndexSearch::Tuple(search), ..
                            }, .. } if search.bound.len() == 1) => on.clear(),
                        _ => return None,
                    }
                }
                if condition.output == JoinOutput::Anti {
                    filters.clear();
                }
                let left_input = if matches!(*left,Self::Scan(_)) { project(outer) } else { outer };
                let mut lhs = left.render(access, left_input, filters)?;
                let mut rhs = match (*right, inner) {
                    (Self::Scan(range), Inner::Table(table)) => {
                        vec![range.scan(access, table, false)?]
                    }
                    (Self::Join { left, .. }, Inner::Table(table)) if condition.output == JoinOutput::Anti => {
                        let Self::Scan(range) = *left else { return None };
                        vec![range.scan(access, table, false)?]
                    }
                    (tree, Inner::Query(plan)) => {
                        tree.render(access, project(&plan.root), &mut right_filters)?
                    }
                    _ => return None,
                };
                let suffix = match (condition.output, condition.left_nulls.is_some()) {
                    (JoinOutput::Matches, false) => "",
                    (JoinOutput::Anti, false) => " Anti",
                    (JoinOutput::PreserveLeft { .. }, false) => " Left",
                    (JoinOutput::Matches, true) => " Right",
                    (JoinOutput::PreserveLeft { .. }, true) => " Full",
                    _ => return None,
                };
                let mut lines = match method {
                    JoinMethod::HashPairs { keys, build_left: false, .. }
                        if keys.len() == 1 && on.len() > 1 && condition.left_nulls.is_some() => {
                        let (index, pair) = hash_clause?;
                        on.remove(index);
                        let mut hash = vec!["Hash".into()];
                        child(&mut hash, rhs);
                        rhs = hash;
                        vec![
                            format!("Hash{suffix} Join"),
                            format!("  Hash Cond: {pair}"),
                            format!("  Join Filter: {}", conjunction(&on)),
                        ]
                    }
                    JoinMethod::HashPairs { keys, build_left: false, .. }
                        if keys.len() == on.len() && keys.len() > 1
                            && matches!(condition.output, JoinOutput::PreserveLeft { .. })
                            && condition.left_nulls.is_none() => {
                        let terms = equality?.into_iter().map(|[a,b]| format!("({a} = {b})")).collect::<Vec<_>>();
                        rhs = scope::wrap("Hash", rhs);
                        vec![format!("Hash{suffix} Join"), format!("  Hash Cond: {}", conjunction(&terms))]
                    }
                    JoinMethod::Hash { .. } | JoinMethod::HashPairs { .. } if on.len() == 1 => {
                        let mut terms = equality?.pop()?;
                        let suffix = if matches!(
                            method,
                            JoinMethod::HashPairs {
                                build_left: true,
                                ..
                            }
                        ) {
                            terms.swap(0, 1);
                            std::mem::swap(&mut lhs, &mut rhs);
                            match suffix {
                                " Left" => " Right",
                                " Anti" => " Right Anti",
                                " Right" => " Left",
                                other => other,
                            }
                        } else {
                            suffix
                        };
                        let mut hash = vec!["Hash".into()];
                        child(&mut hash, rhs);
                        rhs = hash;
                        vec![
                            format!("Hash{suffix} Join"),
                            format!("  Hash Cond: ({} = {})", terms[0], terms[1]),
                        ]
                    }
                    JoinMethod::MergeFromRight { keys } if keys.len() == 1 && on.len() == 1
                        && matches!(condition.output,JoinOutput::PreserveLeft {..}) => {
                        let [a,b] = equality?.pop()?;
                        std::mem::swap(&mut lhs,&mut rhs);
                        rhs=sorted(rhs,&a);
                        vec!["Merge Right Join".into(),format!("  Merge Cond: ({b} = {a})")]
                    }
                    JoinMethod::OrderedFull { keys, .. } if keys.len() == on.len() => {
                        std::mem::swap(&mut lhs, &mut rhs);
                        let terms = equality?
                            .into_iter()
                            .map(|[a, b]| format!("({b} = {a})"))
                            .collect::<Vec<_>>();
                        vec![
                            format!("Merge{suffix} Join"),
                            format!("  Merge Cond: {}", conjunction(&terms)),
                        ]
                    }
                    JoinMethod::Merge { keys }
                        if !keys.is_empty()
                            && matches!(outer.as_ref(), Node::Sort { .. })
                            && matches!(inner, Inner::Query(_))
                            && keys.len() <= on.len() =>
                    {
                        let mut lines = vec![
                            format!("Merge{suffix} Join"),
                            format!("  Merge Cond: {}", conjunction(&on[..keys.len()])),
                        ];
                        if keys.len() < on.len() {
                            lines
                                .push(format!("  Join Filter: {}", conjunction(&on[keys.len()..])));
                        }
                        if let Inner::Query(plan) = inner {
                            if matches!(project(&plan.root), Node::Scan { .. }) {
                                // The merge executor retains rows for mark/restore
                                // when its input has no sort buffer of its own.
                                let mut materialized = vec!["Materialize".into()];
                                child(&mut materialized, rhs);
                                rhs = materialized;
                            }
                        }
                        lines
                    }
                    JoinMethod::Merge { keys } if keys.len() == 1 && on.len() == 1
                        && matches!(outer.as_ref(), Node::Scan { .. }) && matches!(inner, Inner::Table(_)) => {
                        let [a,b] = equality?.pop()?;
                        lhs = sorted(lhs, &a);
                        rhs = sorted(rhs, &b);
                        vec![format!("Merge{suffix} Join"),format!("  Merge Cond: ({a} = {b})")]
                    }
                    JoinMethod::ConstantFull { matches } if suffix == " Full" => {
                        let mut lines = vec!["Merge Full Join".into()];
                        if !matches { lines.push("  Join Filter: false".into()); }
                        let mut materialized = vec!["Materialize".into()];
                        child(&mut materialized, rhs);
                        rhs = materialized;
                        lines
                    }
                    JoinMethod::NestedLoop { probe: None } => {
                        let mut lines = vec![if suffix.is_empty() {
                            "Nested Loop".into()
                        } else {
                            format!("Nested Loop{suffix} Join")
                        }];
                        if matches!(condition.reuse, InnerReuse::Filtered { .. }) {
                            rhs.push(format!("  Filter: {}", conjunction(&unqualified?)));
                        } else if !on.is_empty() && on != ["true"] {
                            lines.push(format!("  Join Filter: {}", conjunction(&on)));
                        }
                        match condition.reuse {
                            InnerReuse::Materialize | InnerReuse::Filtered { .. } => {
                                let mut mat = vec!["Materialize".into()];
                                child(&mut mat, rhs);
                                rhs = mat;
                            }
                            InnerReuse::Scan | InnerReuse::Empty => (),
                            _ => return None,
                        }
                        lines
                    }
                    _ => return None,
                };
                child(&mut lines, lhs);
                child(&mut lines, rhs);
                Some(lines)
            }
            _ => None,
        }
    }
}

pub(super) fn conjunction(terms: &[String]) -> String {
    if terms.len() == 1 {
        terms[0].clone()
    } else {
        format!("({})", terms.join(" AND "))
    }
}

// A pulled-up reference to a forwarded column uses the underlying range
// name, even when a null test must stay above the derived join.
fn term(
    resolver: catalog::Resolver<'_, '_>,
    q: &Query<'_>,
    e: &Expr,
    qualified: bool,
) -> Option<String> {
    let mut field = e.clone();
    let mut source = None;
    let mut valid = true;
    field.substitute_columns(&mut |v, levels| {
        if levels != 0 || source.is_some_and(|i| i != v.relation) {
            valid = false;
            return None;
        }
        source = Some(v.relation);
        if let (
            ColumnIdentity::Output(i),
            Some(RangeTableEntry::Derived {
                query,
                lateral: false,
                ..
            }),
        ) = (v.identity, q.relations.get(v.relation.0))
        {
            if (query.relations.len() > 1 || query.relations.len()==1 && query.filter.is_empty()
                && !query.options.distinct && query.grouping.is_none() && query.set.is_none()
                && query.projection.iter().all(|p|matches!(p.expression,Expr::Column(_) | Expr::Boolean(_))))
                && query.order.is_empty()
                && query.limit.is_none()
                && query.grouping.is_none()
            {
                if let Some(item) = query.projection.get(i.0) {
                    if matches!(item.expression, Expr::Column(_)) {
                        return Some(item.expression.clone());
                    }
                }
            }
        }
        valid = false;
        None
    });
    if let Some(id) = source.filter(|_| valid) {
        if let RangeTableEntry::Derived { query, .. } = q.relations.get(id.0)? {
            return resolver.plan_term(None, query, &field, qualified).ok();
        }
    }
    resolver.plan_term(None, q, e, qualified).ok()
}

pub(in super::super) struct JoinedExists {
    outer: Range,
    inner: Tree,
}

impl JoinedExists {
    pub(super) fn capture(r: catalog::Resolver<'_, '_>, q: &Query<'_>) -> Option<Self> {
        let [outer] = q.relations.as_slice() else {
            return None;
        };
        let [sub] = q.subqueries.as_slice() else {
            return None;
        };
        if q.projection.len()!=1 || !q.filter.is_empty() || !q.order.is_empty()
            || !sub.filter.is_empty() || sub.grouping.is_some()
            || !sub.sources.nodes.iter().any(|(_,source)|matches!(source,
                Source::Join{conditions,..} if conditions.iter().any(|p|p.any_child(Expr::references_outer)))) {
            return None;
        }
        Some(Self {
            outer: Range::new(outer)?,
            inner: Tree::scoped(r, Some(q), sub, sub.sources.root_id()?)?,
        })
    }

    pub(super) fn render(self, access: &Access<'_>, node: &Node) -> Option<Vec<String>> {
        let Node::ScalarApply { outer, probes } = project(node) else {
            return None;
        };
        let [probe] = probes.as_slice() else {
            return None;
        };
        if !matches!(probe.kind, plan::ProbeKind::Exists) || probe.independent {
            return None;
        }
        let Node::BindOuter { input } = project(&probe.input) else {
            return None;
        };
        let mut lines = vec![self.outer.path(access, outer, false)?];
        let mut sub = vec!["SubPlan exists_1".to_owned()];
        child(&mut sub, self.inner.render(access, input, &mut Vec::new())?);
        lines.extend(sub.into_iter().map(|s| format!("  {s}")));
        Some(lines)
    }
}
