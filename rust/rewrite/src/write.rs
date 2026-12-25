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

//! Expand write rules before planning. The caller owns catalog
//! lookups, permissions and locks. The expansion owns all parent links,
//! event image bindings and the order of the resulting commands.

mod expand;
mod view;
pub use expand::{ActionInput, BoundAction, Catalog, Expansion, Source, Target};
pub use view::{base_field, OmittedColumns, View};

use super::{ExpansionKind, Rewriter};
use query::{codec::Oid, dml_rule::TARGET, BoundParameter, BoundWrite, DmlRule, Expr, Var, WriteKind};

/// Each NEW reference can evaluate a volatile assignment independently.
/// OLD references share a stored value, and target columns stay local.
fn capture_images(action: &mut BoundWrite) -> Vec<Var> {
    let mut references = Vec::new();
    action.for_each_expr_mut(|expr| capture(expr, &mut references));
    references
}

fn capture(expr: &mut Expr, references: &mut Vec<Var>) {
    expr.substitute_columns(&mut |var, _| {
        if var.relation == TARGET {
            return None;
        }
        let shared = if var.relation == query::dml_rule::OLD {
            references.iter().position(|v| v == &var)
        } else {
            None
        };
        let index = shared.unwrap_or_else(|| {
            references.push(var.clone());
            references.len() - 1
        });
        Some(Expr::Parameter(BoundParameter::Value { index, parameter_type: var.column_type.sql_type }))
    });
}

/// A field to read from an event image. Its expression is now local to
/// the physical row, so code generation need not know the OLD/NEW slots.
pub struct Field {
    pub old: bool,
    pub expr: Expr,
}

impl From<Var> for Field {
    fn from(mut var: Var) -> Self {
        let old = var.relation == query::dml_rule::OLD;
        var.relation = TARGET;
        Self { old, expr: Expr::Column(query::ColumnRef::Column(var)) }
    }
}

pub struct Test {
    pub fields: Vec<Field>,
    pub expr: Expr,
}

impl Test {
    fn bind(mut expr: Expr) -> Self {
        let mut fields = Vec::new();
        expr.substitute_columns(&mut |mut var, _| {
            fields.push(Field::from(var.clone()));
            var.relation = TARGET;
            var.identity = query::ColumnIdentity::Catalog(query::CatalogColumnId(fields.len() as u64));
            Some(Expr::Column(query::ColumnRef::Column(var)))
        });
        Self { fields, expr }
    }
}

pub struct Event<T, A> {
    pub relation: Oid,
    pub target: T,
    pub kind: WriteKind,
    /// Matching rules in rule-name order.
    pub rules: Vec<DmlRule<A>>,
}

pub struct Product<T> {
    pub target: T,
    pub kind: WriteKind,
    pub can_set_tag: bool,
    /// Keep the original only where none of these tests is TRUE.
    pub exclusions: Vec<Test>,
}

impl<E> Rewriter<E> {
    pub(super) fn write<T, A>(
        &self,
        statement: Event<T, A>,
        mut fire: impl FnMut(&T, Option<&Expr>, A) -> Result<Event<T, A>, E>,
    ) -> Result<Vec<Product<T>>, E> {
        let mut products = Vec::with_capacity(1);
        let event = statement.kind;
        let mut expansion = Traversal { path: Vec::new(), visited: 0, rewriter: self, fire: &mut fire };
        expansion.expand(statement, true, &mut products)?;
        // The original owns the command count. If suppressed, only the last
        // INSTEAD product of the same command type can take its place.
        let mut found = false;
        for product in products.iter_mut().rev() {
            product.can_set_tag &= !found && product.kind == event;
            found |= product.can_set_tag;
        }
        Ok(products)
    }
}

struct Traversal<'a, E, F> {
    path: Vec<(Oid, WriteKind)>,
    visited: usize,
    rewriter: &'a Rewriter<E>,
    fire: &'a mut F,
}

impl<E, F> Traversal<'_, E, F> {
    fn expand<T, A>(
        &mut self,
        statement: Event<T, A>,
        can_set_tag: bool,
        products: &mut Vec<Product<T>>,
    ) -> Result<(), E>
    where
        F: FnMut(&T, Option<&Expr>, A) -> Result<Event<T, A>, E>,
    {
        let Event { relation, target, kind, rules } = statement;
        let event = (relation, kind);
        self.rewriter.visit(ExpansionKind::Rule, &self.path, &event, &mut self.visited)?;
        let start = products.len();
        // An unconditional INSTEAD (even NOTHING) lets a conditional
        // sibling report its count. Otherwise the original keeps the tag.
        let keep = !rules.iter().any(DmlRule::replaces_original);
        let mut exclusions = Vec::new();
        if !rules.is_empty() {
            self.path.push(event);
            for rule in rules {
                for action in rule.actions {
                    let next = (self.fire)(&target, rule.condition.as_ref(), action)?;
                    self.expand(next, can_set_tag && !keep && rule.instead, products)?;
                }
                if rule.instead {
                    exclusions.extend(rule.condition.map(Test::bind));
                }
            }
            self.path.pop();
        }
        if keep {
            // INSERT products run after the original. UPDATE and DELETE
            // products must see the old rows and run before it.
            let position = if kind == WriteKind::Insert { start } else { products.len() };
            products.insert(position, Product { target, kind, can_set_tag, exclusions });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Failure;

    const REWRITER: Rewriter<Failure> = Rewriter::new(|e| e);

    fn insert(id: u32, rules: Vec<DmlRule<u32>>) -> Event<u32, u32> {
        Event { relation: Oid(id), target: id, kind: WriteKind::Insert, rules }
    }

    #[test]
    fn only_active_ancestors_are_recursive() {
        let also = || DmlRule { condition: None, instead: false, actions: vec![2] };
        let root = insert(1, vec![also(), also()]);
        let products = REWRITER.write(root, |_, _, id| Ok(insert(id, vec![]))).ok().unwrap();
        let commands: Vec<_> = products.iter().map(|p| (p.target, p.can_set_tag)).collect();
        assert_eq!(commands, [(1, true), (2, false), (2, false)]);
        let recursive = REWRITER.write(insert(1, vec![also()]), |_, _, id| Ok(insert(id, vec![also()])));
        assert!(matches!(recursive, Err(Failure::Recursion(ExpansionKind::Rule))));
    }

    #[test]
    fn only_the_last_replacement_reports_its_count() {
        let instead =
            |action: Option<u32>| DmlRule { condition: None, instead: true, actions: action.into_iter().collect() };
        let root = insert(1, vec![instead(Some(2)), instead(Some(3)), instead(None)]);
        let products = REWRITER.write(root, |_, _, id| Ok(insert(id, vec![]))).ok().unwrap();
        let commands: Vec<_> = products.iter().map(|p| (p.target, p.can_set_tag)).collect();
        assert_eq!(commands, [(2, false), (3, true)]);
        let suppressed = insert(1, vec![instead(None)]);
        assert!(REWRITER.write(suppressed, |_, _, _| unreachable!()).ok().unwrap().is_empty());
    }

    #[test]
    fn a_different_event_cannot_claim_the_original_count() {
        let root = insert(1, vec![DmlRule { condition: None, instead: true, actions: vec![2, 3] }]);
        let products = REWRITER
            .write(root, |_, _, id| {
                let mut child = insert(id, vec![]);
                if id == 3 {
                    child.kind = WriteKind::Delete;
                }
                Ok(child)
            })
            .ok()
            .unwrap();
        let tags: Vec<_> = products.iter().filter(|p| p.can_set_tag).map(|p| p.target).collect();
        assert_eq!(tags, [2]);
    }

    #[test]
    fn long_acyclic_chains_stop_at_the_budget() {
        let next = |id| DmlRule { condition: None, instead: true, actions: vec![id + 1] };
        let result = REWRITER.write(insert(1, vec![next(1)]), |_, _, id| Ok(insert(id, vec![next(id)])));
        assert!(matches!(result, Err(Failure::Limit(ExpansionKind::Rule))));
    }

    #[test]
    fn siblings_share_the_statement_budget() {
        let expand = |count| {
            let rule = DmlRule { condition: None, instead: false, actions: vec![2; count] };
            REWRITER.write(insert(1, vec![rule]), |_, _, id| Ok(insert(id, vec![])))
        };
        assert_eq!(expand(4095).ok().unwrap().len(), 4096);
        assert!(matches!(expand(4096), Err(Failure::Limit(ExpansionKind::Rule))));
    }

    #[test]
    fn update_products_precede_the_original_and_do_not_take_its_tag() {
        let mut root = insert(1, vec![DmlRule { condition: None, instead: false, actions: vec![2] }]);
        root.kind = WriteKind::Update;
        let result = REWRITER.write(root, |_, _, id| Ok(insert(id, vec![]))).ok().unwrap();
        assert_eq!(result[0].target, 2);
        assert!(!result[0].can_set_tag);
        assert_eq!(result[1].target, 1);
        assert!(result[1].can_set_tag);
    }
}

#[cfg(test)]
mod statement_tests {
    use super::*;
    use crate::{Failure, Input, Product, Write};
    use query::BoundMerge;

    #[test]
    fn statement_expansion_keeps_a_merge_in_one_command() {
        let actions = BoundMerge::try_bind(3, [1, 2], |id| Ok::<_, Failure>(id)).ok().unwrap();
        let commands = Rewriter::new(|e| e).rewrite(Input::<Failure, u32>::Merge(actions)).ok().unwrap();
        let [Product::Merge(merge)] = commands.as_slice() else { panic!("unexpected split") };
        assert_eq!(merge.first, 3);
        assert_eq!(merge.remaining, [1, 2]);
    }

    #[test]
    fn statement_expansion_can_change_the_command_kind() {
        let event = Event {
            relation: Oid(1),
            target: 1,
            kind: WriteKind::Delete,
            rules: vec![DmlRule { condition: None, instead: true, actions: vec![2] }],
        };
        let commands = Rewriter::new(|e| e)
            .rewrite(Input::Write(Write {
                event,
                fire: &mut |_, _, target| {
                    Ok::<_, Failure>(Event { relation: Oid(target), target, kind: WriteKind::Insert, rules: vec![] })
                },
            }))
            .ok()
            .unwrap();
        let [Product::Write(command)] = commands.as_slice() else { panic!("expected a single insert") };
        assert_eq!(command.kind, WriteKind::Insert);
        assert_eq!(command.target, 2);
        assert!(!command.can_set_tag);
    }
}
