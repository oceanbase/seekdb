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

//! Snapshot-local dependency traversal. Collect the entire union before
//! rejecting normal dependencies or deleting any rows.
use super::*;
use crate::DependencyEdge;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DropBehavior {
    Restrict,
    Cascade,
}

/// A deletion closure is tied to the writer that read the graph. A lock
/// conflict or a stale descriptor discards the entire statement attempt.
pub struct DependencyClosure<'a> {
    writer: Writer<'a>,
    order: Vec<ObjectAddress>,
    selected: BTreeSet<ObjectAddress>,
}

impl CatalogEdit<'_> {
    pub fn dependency_closure(
        &self,
        roots: &[ObjectAddress],
        behavior: DropBehavior,
    ) -> Result<DependencyClosure<'_>, Error> {
        let writer = self.writer();
        let order = deletion_order(roots, behavior, |object, direction| {
            let rows = match direction {
                Direction::Incoming => writer.read.incoming(object)?,
                Direction::Outgoing => writer.read.outgoing(object)?,
            };
            rows.iter().map(Dependency::edge).collect()
        })?;
        // Explicit targets have already been locked. Cascade can also
        // discover views through a source column or a namespace.
        for address in &order {
            if address.class_id != Class::DEF.oid || address.sub_id != 0 || roots.contains(address)
            {
                continue;
            }
            let class = writer.read.require::<Class>(address.object_id)?;
            if class.relkind == "v" {
                let ns = writer.read.require::<Namespace>(class.relnamespace)?;
                self.lock_view_for_drop(TableName {
                    schema: &ns.nspname,
                    table: &class.relname,
                })?;
            }
        }
        Ok(DependencyClosure {
            writer,
            selected: order.iter().copied().collect(),
            order,
        })
    }

    /// A table lock protects its row type, attributes, defaults, constraints
    /// and indexes. A namespace lock protects membership while we lock tables.
    pub fn lock_schema_for_drop(&self, name: &str) -> Result<ObjectAddress, Error> {
        let namespace = self.lock_namespace(self.writer().read, name, true)?;
        Ok(ObjectAddress::namespace(namespace.oid))
    }
}

enum Direction {
    Incoming,
    Outgoing,
}

fn deletion_order(
    roots: &[ObjectAddress],
    behavior: DropBehavior,
    mut edges: impl FnMut(ObjectAddress, Direction) -> Result<Vec<DependencyEdge>, Error>,
) -> Result<Vec<ObjectAddress>, Error> {
    let roots: BTreeSet<_> = roots.iter().copied().collect();
    let mut pending: Vec<_> = roots.iter().copied().collect();
    let mut children = BTreeMap::new();
    let mut required = BTreeSet::new();
    while let Some(object) = pending.pop() {
        if children.contains_key(&object) || children.contains_key(&object.parent()) {
            continue;
        }
        // An internal component cannot be dropped on its own, even with
        // CASCADE. Reaching it indirectly redirects deletion to its owner.
        for edge in edges(object, Direction::Outgoing)? {
            if edge.kind != DependencyKind::Internal || edge.dependent != object {
                continue;
            }
            if roots.contains(&object) {
                required.insert(edge.referenced);
            } else {
                pending.push(edge.referenced);
            }
        }
        let mut next = Vec::new();
        for edge in edges(object, Direction::Incoming)? {
            next.push(edge.dependent);
            if edge.kind == DependencyKind::Normal && behavior == DropBehavior::Restrict {
                // It may also be an explicit root or reachable by an auto edge.
                required.insert(edge.dependent);
            } else {
                pending.push(edge.dependent);
            }
        }
        children.insert(object, next);
    }
    let covering = |object: ObjectAddress| {
        if children.contains_key(&object.parent()) {
            object.parent()
        } else {
            object
        }
    };
    if required
        .iter()
        .any(|&object| !children.contains_key(&covering(object)))
    {
        return Err(Error::DependentObjects);
    }

    // A later root can cover an earlier column. Normalize after collecting
    // all roots, then emit each object once, dependents before references.
    let mut order = Vec::with_capacity(children.len());
    let mut visited = BTreeSet::new();
    let mut stack = Vec::new();
    for &start in children.keys() {
        stack.push((covering(start), false));
        while let Some((object, expanded)) = stack.pop() {
            if expanded {
                order.push(object);
            } else if visited.insert(object) {
                stack.push((object, true));
                for &child in children.get(&object).ok_or(Error::InvalidCatalog)? {
                    stack.push((covering(child), false));
                }
            }
        }
    }
    Ok(order)
}

impl DependencyClosure<'_> {
    pub fn drops_table(&self, edit: &TableEdit) -> bool {
        self.selected
            .contains(&ObjectAddress::relation(edit.before.oid))
    }

    /// The graph determines which secondary roots leave a surviving table.
    pub fn detach_indexes(&self, edit: &mut TableEdit) -> Vec<TabletId> {
        edit.table
            .indexes
            .extract_if(.., |index| {
                self.selected.contains(&ObjectAddress::relation(index.oid))
            })
            .map(|index| index.tablet)
            .collect()
    }

    /// Only whole ordinary tables retire a base tablet. Secondary tablets
    /// follow the locked table descriptor, including on a schema cascade.
    pub fn additional_tables(
        &self,
        locked: &[TableEdit],
    ) -> Result<Vec<(String, String, Oid)>, Error> {
        let read = self.writer.read;
        let known: BTreeSet<_> = locked
            .iter()
            .map(|e| e.before.oid)
            .chain(
                locked
                    .iter()
                    .flat_map(|e| e.table.indexes.iter().map(|idx| idx.oid)),
            )
            .collect();
        let mut tables = Vec::new();
        for object in &self.order {
            if object.class_id == Class::DEF.oid
                && object.sub_id == 0
                && !known.contains(&object.object_id)
            {
                let relation = read.require::<Class>(object.object_id)?;
                match relation.relkind.as_str() {
                    "r" => {
                        let ns = read.require::<Namespace>(relation.relnamespace)?;
                        tables.push((ns.nspname, relation.relname, relation.oid));
                    }
                    "v" => {}
                    "i" => {
                        // Standalone secondary indexes must have a locked owner.
                        // A schema cascade also covers the owner in this plan.
                        let index = read.require::<IndexEntry>(relation.oid)?;
                        if !known.contains(&index.indrelid)
                            && !self
                                .selected
                                .contains(&ObjectAddress::relation(index.indrelid))
                        {
                            return Err(Error::InvalidCatalog);
                        }
                    }
                    _ => return Err(Error::InvalidCatalog),
                }
            }
        }
        tables.sort_unstable();
        Ok(tables)
    }

    pub fn apply(self) -> Result<(), Error> {
        for object in self.order {
            self.writer.remove_object(object)?;
        }
        Ok(())
    }
}

impl Writer<'_> {
    fn remove_object(self, object: ObjectAddress) -> Result<(), Error> {
        let ObjectAddress {
            class_id: classid,
            object_id: oid,
            ..
        } = object;
        for dep in self.read.outgoing(object)? {
            self.remove(&dep)?;
        }
        if object.sub_id != 0 {
            // The table revision publishes the pg_attribute tombstone.
            return Ok(());
        }
        match classid {
            id if id == Class::DEF.oid => {
                let class = self.read.require::<Class>(oid)?;
                if class.relkind == "i" {
                    self.remove(&self.read.require::<IndexEntry>(oid)?)?;
                }
                for attr in self.read.attributes(oid)? {
                    self.remove(&attr)?;
                }
                self.remove(&class)?;
            }
            id if id == Rewrite::DEF.oid => self.remove(&self.read.require::<Rewrite>(oid)?)?,
            id if id == Namespace::DEF.oid => self.remove(&self.read.require::<Namespace>(oid)?)?,
            id if id == TypeDefinition::DEF.oid => {
                let ty = self.read.require::<TypeDefinition>(oid)?;
                if ty.typtype == "e" {
                    for member in self.read.enum_members(oid)? {
                        self.remove(&member)?;
                    }
                }
                self.remove(&ty)?;
            }
            id if id == DefaultExpr::DEF.oid => {
                self.remove(&self.read.require::<DefaultExpr>(oid)?)?
            }
            id if id == Constraint::DEF.oid => {
                self.remove(&self.read.require::<Constraint>(oid)?)?
            }
            _ => return Err(Error::InvalidCatalog),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use DependencyKind::{Auto, Internal, Normal};
    use DropBehavior::{Cascade, Restrict};

    // These graph shapes require object kinds that SQL cannot create yet.
    fn plan(
        roots: &[ObjectAddress],
        behavior: DropBehavior,
        edges: &[(ObjectAddress, ObjectAddress, DependencyKind)],
    ) -> Result<Vec<ObjectAddress>, Error> {
        deletion_order(roots, behavior, |address, direction| {
            Ok(edges
                .iter()
                .filter_map(|&(dependent, referenced, kind)| {
                    let target = match direction {
                        Direction::Incoming => referenced,
                        Direction::Outgoing => dependent,
                    };
                    address.includes(target).then_some(DependencyEdge {
                        dependent,
                        referenced,
                        kind,
                    })
                })
                .collect())
        })
    }

    #[test]
    fn restrict_checks_the_union_before_deciding_which_edges_block() {
        let a = ObjectAddress::relation(Oid(1));
        let b = ObjectAddress::relation(Oid(2));
        let c = ObjectAddress::constraint(Oid(1));
        let edges = [(c, a, Normal), (c, b, Auto)];
        assert!(matches!(
            plan(&[a], Restrict, &edges),
            Err(Error::DependentObjects)
        ));
        for roots in [&[a, b, a], &[b, a, b]] {
            let order = plan(roots, Restrict, &edges).unwrap();
            assert_eq!(order.len(), 3);
            assert_eq!(order[0], c);
        }
        assert_eq!(plan(&[c, a], Restrict, &edges).unwrap(), [c, a]);
    }

    #[test]
    fn internal_component_redirects_indirect_cascade_to_its_owner() {
        let source = ObjectAddress::relation(Oid(1));
        let owner = ObjectAddress::constraint(Oid(2));
        let part = ObjectAddress::relation(Oid(3));
        let edges = [(part, owner, Internal), (part, source, Normal)];
        assert!(matches!(
            plan(&[part], Cascade, &edges),
            Err(Error::DependentObjects)
        ));
        assert_eq!(
            plan(&[part, owner], Restrict, &edges).unwrap(),
            [part, owner]
        );
        let order = plan(&[source], Cascade, &edges).unwrap();
        assert_eq!(order.len(), 3);
        assert_eq!(order[0], part);
        assert!(order.contains(&owner));
    }

    #[test]
    fn whole_object_subsumes_a_previously_selected_column() {
        let table = ObjectAddress::relation(Oid(4));
        let first = ObjectAddress::column(Oid(4), 1).unwrap();
        let second = ObjectAddress::column(Oid(4), 2).unwrap();
        let a = ObjectAddress::default_expr(Oid(5));
        let b = ObjectAddress::constraint(Oid(6));
        let edges = [(a, first, Auto), (b, second, Auto)];
        assert_eq!(plan(&[first], Restrict, &edges).unwrap(), [a, first]);
        let order = plan(&[first, table], Restrict, &edges).unwrap();
        assert_eq!(order.len(), 3);
        assert_eq!(order[2], table);
        assert!(order.contains(&a) && order.contains(&b));
    }

    #[test]
    fn cycles_terminate_without_deleting_any_member_twice() {
        let a = ObjectAddress::relation(Oid(9));
        let b = ObjectAddress::type_definition(Oid(9));
        let edges = [(b, a, Internal), (a, b, Normal)];
        let order = plan(&[a], Restrict, &edges).unwrap();
        assert_eq!(order.len(), 2);
        assert!(order.contains(&a) && order.contains(&b));
    }
}
