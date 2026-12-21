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

//! Render the target leaves and the independently planned EXISTS input.
use super::*;
use crate::session::write::partition_exists::Names;
use executor::plan::{Inner, InnerReuse, JoinMethod, JoinOutput, PhysicalNode, Projection};
use scalar::PhysicalExprKind as Kind;

type Node = PhysicalNode<crate::rows::BindingId, catalog::Oid>;

fn alias(table: &Relation, name: &[u8]) -> Option<String> {
    let mut label = relation(table, false);
    let alias = ident(name).ok()?;
    if alias != label {
        label.push(' ');
        label.push_str(&alias)
    }
    Some(label)
}

fn scan(access: &Access<'_>, node: &Node, name: &[u8]) -> Option<Tree> {
    let Node::Scan { table, .. } = node else {
        return None;
    };
    let relation = access.resolve(table).ok()?;
    Some(Tree::node(format!(
        "Seq Scan on {}",
        alias(&relation, name)?
    )))
}

fn source(access: &Access<'_>, node: &Node, inputs: &[Vec<u8>]) -> Option<Tree> {
    let Node::Projection {
        input,
        expressions: Projection::Prefix(0),
    } = node
    else {
        return None;
    };
    if let [name] = inputs {
        return scan(access, input, name);
    }
    let [left, sub, right] = inputs else {
        return None;
    };
    let Node::Join {
        outer,
        inner: Inner::Query(plan),
        method: JoinMethod::NestedLoop { probe: None },
        condition: c,
    } = input.as_ref()
    else {
        return None;
    };
    if !c.lateral || c.output != JoinOutput::Matches || !c.predicates.is_empty() {
        return None;
    }
    let mut join = Tree::node("Nested Loop");
    join.child(scan(access, outer, left)?);
    let (input, limit) = match &plan.root {
        Node::Limit { input, .. } => (input.as_ref(), true),
        n => (n, false),
    };
    let Node::Projection {
        input,
        expressions: Projection::Prefix(0),
    } = input
    else {
        return None;
    };
    let Node::BindOuter { input } = input.as_ref() else {
        return None;
    };
    let mut inner = scan(access, input, right)?;
    if limit {
        let mut cap = Tree::node("Limit");
        cap.child(inner);
        inner = cap;
    }
    let mut child = Tree::node(format!("Subquery Scan on {}", ident(sub).ok()?));
    child.child(inner);
    join.child(child);
    Some(join)
}

pub(super) fn describe(
    access: &Access<'_>,
    table: &Relation,
    names: &Names,
    node: &Node,
) -> Option<Tree> {
    let Node::Projection { input, .. } = node else {
        return None;
    };
    let Node::Join {
        outer,
        inner: Inner::Query(plan),
        method: JoinMethod::NestedLoop { probe: None },
        condition: c,
    } = input.as_ref()
    else {
        return None;
    };
    if c.lateral || c.output != JoinOutput::Semi || !c.predicates.is_empty() {
        return None;
    }
    let Node::Append { children } = outer.as_ref() else {
        return None;
    };
    let mut root = Tree::node(format!("Delete on {}", alias(table, &names.target)?));
    let mut append = Tree::node("Append");
    for (i, child) in children.iter().enumerate() {
        let Node::Filter { input, predicates } = child else {
            return None;
        };
        let [test] = predicates.as_slice() else {
            return None;
        };
        let Kind::IsNull(arg) = test.kind() else {
            return None;
        };
        let column = ident(&table.codec().columns().get(arg.input_slot()?.0)?.name).ok()?;
        let Node::Scan { table: id, .. } = input.as_ref() else {
            return None;
        };
        let binding = access.binding(id).ok()?;
        let mut leaves = binding.leaves();
        let (_, leaf) = leaves.next()?;
        if leaves.next().is_some() || table.oid() != binding.table.oid() {
            return None;
        }
        let name = quote(format!(
            "{}_{}",
            std::str::from_utf8(&names.target).ok()?,
            i + 1
        ));
        let label = format!("{} {name}", relation(leaf, false));
        root.detail(format!("Delete on {label}"));
        let mut scan = Tree::node(format!("Seq Scan on {label}"));
        scan.detail(format!("Filter: ({column} IS NULL)"));
        append.child(scan);
    }
    let mut join = Tree::node("Nested Loop Semi Join");
    join.child(append);
    let mut inner = source(access, &plan.root, &names.inputs)?;
    if c.reuse == InnerReuse::Materialize {
        let mut buffer = Tree::node("Materialize");
        buffer.child(inner);
        inner = buffer;
    }
    join.child(inner);
    root.child(join);
    Some(root)
}
