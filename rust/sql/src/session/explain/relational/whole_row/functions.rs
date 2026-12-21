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

//! Carry the origin of a constant USING key across a full merge and
//! reconstruct the row passed to a function above the merge.
use super::*;

struct FunctionRange {
    name: String,
    alias: String,
    field: String,
}

impl FunctionRange {
    fn capture<'a>(
        resolver: catalog::Resolver<'_, '_>,
        entry: &'a RangeTableEntry<'_>,
    ) -> Option<(Self, &'a Expr)> {
        let RangeTableEntry::Generator {
            argument:
                Expr::Call {
                    function: Function::Procedure(p),
                    operands,
                    ..
                },
            alias,
            columns,
            ordinality: false,
            ..
        } = entry
        else {
            return None;
        };
        let [arg] = operands.as_ref() else {
            return None;
        };
        let [column] = columns.as_slice() else {
            return None;
        };
        let alias = quote(String::from_utf8(alias.to_vec()).ok()?);
        let field = format!("{alias}.{}", quote(String::from_utf8(column.clone()).ok()?));
        let name = resolver.function_label(p.oid).ok()?;
        Some((Self { name, alias, field }, arg))
    }
    fn emit(&self, tree: &mut Tree, argument: &str) {
        let schema = if self.name.contains('.') {
            ""
        } else {
            "pg_catalog."
        };
        let alias = if self.name == self.alias {
            String::new()
        } else {
            format!(" {}", self.alias)
        };
        tree.node(
            &format!("Function Scan on {schema}{}{alias}", self.name),
            std::slice::from_ref(&self.field),
        );
        tree.attr("Function Call", &format!("{}({argument})", self.name));
    }
}

struct Init {
    scan: Scan,
    target: String,
}

impl Init {
    fn emit(
        &self,
        access: &Access<'_>,
        tree: &mut Tree,
        probe: &plan::ScalarProbe<BindingId, catalog::Oid>,
        id: usize,
    ) -> Option<()> {
        if !probe.independent || !matches!(probe.kind, ProbeKind::Scalar) {
            return None;
        }
        let Node::Aggregate { input, keys, .. } = strip(&probe.input) else {
            return None;
        };
        if !keys.is_empty() {
            return None;
        }
        let level = tree.pad.len();
        tree.lines.push(format!("{}  InitPlan expr_{id}", tree.pad));
        tree.pad.push_str("  ");
        tree.node("Aggregate", std::slice::from_ref(&self.target));
        let mut node = strip(input);
        if let Node::BindOuter { input } = node {
            node = input;
        }
        self.scan.emit(access, tree, node)?;
        tree.pad.truncate(level);
        Some(())
    }
}

pub(in crate::session::explain) struct Joined {
    targets: Vec<String>,
    output: FunctionRange,
    generator: FunctionRange,
    argument: String,
    init: Vec<Init>,
    filter: String,
    constant: String,
    range: Range,
    fields: Vec<String>,
}

impl Joined {
    pub(in super::super) fn capture(
        resolver: catalog::Resolver<'_, '_>,
        q: &Query<'_>,
    ) -> Option<Self> {
        let [RangeTableEntry::Derived {
            query: child,
            lateral: false,
            joined: true,
            ..
        }, consumer] = q.relations.as_slice()
        else {
            return None;
        };
        if !q.filter.is_empty() || !q.order.is_empty() || !child.filter.is_empty() {
            return None;
        }
        let (output, value) = FunctionRange::capture(resolver, consumer)?;
        let Expr::Call {
            function: Function::Cast,
            operands,
            return_type,
            ..
        } = value
        else {
            return None;
        };
        if return_type.oid() != sql_types::Oid::TEXT
            || !matches!(
                &**operands,
                [Expr::Call {
                    function: Function::WholeRow(query::RelationIndex(0), 0),
                    ..
                }]
            )
        {
            return None;
        }
        let [source, RangeTableEntry::Derived { query: literal, .. }, table] =
            child.relations.as_slice()
        else {
            return None;
        };
        let (generator, arg) = FunctionRange::capture(resolver, source)?;
        let Source::Join {
            kind: JoinKind::Full,
            left,
            ..
        } = child.sources.single_root()?
        else {
            return None;
        };
        let Source::Join {
            kind: JoinKind::Right,
            keys,
            ..
        } = child.sources.get(*left)?
        else {
            return None;
        };
        let [key] = keys.as_slice() else { return None };
        let [target] = literal.projection.as_slice() else {
            return None;
        };
        let Expr::SignedInteger { value, .. } = target.expression else {
            return None;
        };
        let filter = format!("({} = {value})", generator.field);
        let constant = if let Some(key) = &key.coalesced {
            let ty = &key.column_type.sql_type;
            if !ty.is_signed_integer() {
                return None;
            }
            format!("'{value}'::{}", resolver.format_type(ty.oid(), None).ok()?)
        } else {
            resolver
                .plan_term(None, literal, &target.expression, true)
                .ok()?
        };
        let range = Range::new(table)?;
        let fields = child
            .projection
            .iter()
            .skip(1)
            .map(|p| resolver.plan_term(None, child, &p.expression, true).ok())
            .collect::<Option<Vec<_>>>()?;
        let targets = q
            .projection
            .iter()
            .map(|t| match &t.expression {
                Expr::Column(ColumnRef::Column(v)) if v.relation.0 == 1 => {
                    Some(output.field.clone())
                }
                e if !e.depends_on_row() => resolver.plan_term(None, q, e, true).ok(),
                _ => None,
            })
            .collect::<Option<_>>()?;
        let mut init = Vec::new();
        let mut taken = BTreeSet::new();
        let argument = if let Expr::Call {
            function: Function::ArrayConstructor,
            operands,
            ..
        } = arg
        {
            let mut elements = vec![];
            for e in operands.iter() {
                if let Expr::Subquery {
                    index,
                    kind: query::SubqueryKind::Scalar,
                    ..
                } = e
                {
                    if *index != init.len() {
                        return None;
                    }
                    let s = child.subqueries.get(*index)?;
                    let [column] = s.projection.as_slice() else {
                        return None;
                    };
                    let target = resolver.plan_term(None, s, &column.expression, true).ok()?;
                    let scan = Scan::capture(resolver, child, s, &mut taken)?;
                    init.push(Init { scan, target });
                    elements.push(format!("(InitPlan expr_{}).col1", init.len()));
                } else {
                    elements.push(resolver.plan_term(None, child, e, true).ok()?);
                }
            }
            format!("ARRAY[{}]", elements.join(", "))
        } else {
            resolver.plan_term(None, child, arg, true).ok()?
        };
        Some(Self {
            targets,
            output,
            generator,
            argument,
            init,
            filter,
            constant,
            range,
            fields,
        })
    }

    pub(in super::super) fn render(self, access: &Access<'_>, root: &Node) -> Option<Vec<String>> {
        let Node::Join {
            outer,
            inner: Inner::Query(rhs),
            method: JoinMethod::NestedLoop { probe: None },
            condition,
        } = strip(root)
        else {
            return None;
        };
        if !matches!(rhs.root, Node::FunctionScan { .. })
            || !matches!(condition.output, JoinOutput::Matches)
            || !condition.predicates.is_empty()
        {
            return None;
        }
        let Node::Join {
            outer,
            inner: Inner::Table(table),
            method: JoinMethod::ConstantFull { matches: true },
            ..
        } = strip(outer)
        else {
            return None;
        };
        let Node::Join {
            outer,
            inner: Inner::Query(input),
            method: JoinMethod::NestedLoop { probe: None },
            condition,
        } = strip(outer)
        else {
            return None;
        };
        if !matches!(strip(outer), Node::OneRow)
            || !matches!(condition.output, JoinOutput::PreserveLeft { .. })
            || !condition.predicates.is_empty()
        {
            return None;
        }
        let Node::Filter { input, predicates } = &input.root else {
            return None;
        };
        if predicates.len() != 1 {
            return None;
        }
        let Node::FunctionScan { input, .. } = input.as_ref() else {
            return None;
        };
        let mut tree = Tree {
            lines: vec![],
            pad: String::new(),
            verbose: true,
        };
        tree.node("Nested Loop", &self.targets);
        if let Some(args) = input {
            let Node::ScalarApply { outer, probes } = strip(args) else {
                return None;
            };
            if !matches!(**outer, Node::OneRow) || probes.len() != self.init.len() {
                return None;
            }
            for (i, (init, probe)) in self.init.iter().zip(probes).enumerate() {
                init.emit(access, &mut tree, probe, i + 1)?;
            }
        } else if !self.init.is_empty() {
            return None;
        }
        let fields = std::iter::once(format!("({})", self.constant))
            .chain(self.fields.iter().cloned())
            .collect::<Vec<_>>();
        tree.node("Merge Full Join", &fields);
        let merge = tree.pad.len();
        tree.node(
            "Nested Loop Left Join",
            std::slice::from_ref(&self.constant),
        );
        let join = tree.pad.len();
        tree.node("Result", &[]);
        tree.pad.truncate(join);
        self.generator.emit(&mut tree, &self.argument);
        tree.attr("Filter", &self.filter);
        tree.pad.truncate(merge);
        tree.node("Materialize", &self.fields);
        tree.node(&self.range.scan(access, table, true)?, &self.fields);
        tree.pad.clear();
        self.output
            .emit(&mut tree, &format!("(ROW({}))::text", fields.join(", ")));
        Some(tree.lines)
    }
}
