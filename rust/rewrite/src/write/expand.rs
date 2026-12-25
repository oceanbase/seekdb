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

//! Build the logical action tree before the caller plans any writes.
//! Action indices follow parent-first binding order, not execution order.

use super::{capture_images, view, Event, Field, Product, Test, View};
use crate::{Input, Rewriter, Write};
use query::{codec::Oid, dml_rule::Action, BoundWrite, DmlRule, Expr, WriteKind};

pub struct Source<'a, V> {
    pub relation: Oid,
    pub has_rules: bool,
    /// Ordered from the base relation out to the named view.
    pub views: &'a [V],
}

/// The SQL adapter owns locks and privilege checks. Tables and destination
/// metadata stay opaque to the rewriter.
pub trait Catalog {
    type Table;
    type Target;
    type View: View;
    type Error;

    fn source<'a>(&self, table: &'a Self::Table) -> Result<Source<'a, Self::View>, Self::Error>;
    fn rules(&self, relation: Oid, kind: WriteKind) -> Result<Vec<DmlRule<Action<Self::Target>>>, Self::Error>;
    fn open(&self, action: &mut Action<Self::Target>) -> Result<Self::Table, Self::Error>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Root,
    Action(usize),
}

pub enum ActionInput {
    Once(Option<Test>),
    Rows { tests: Vec<Test>, fields: Vec<Field> },
}

impl ActionInput {
    fn bind(parent: &BoundWrite, condition: Option<&Expr>, filter: Option<Expr>, statement: &mut BoundWrite) -> Self {
        let fields = capture_images(statement);
        let filter = filter.map(Test::bind);
        // The event WHERE joins the action to its source even without
        // OLD/NEW references. An unqualified independent action runs once.
        let qualified = parent.filter().is_some_and(|predicates| !predicates.is_empty());
        if !qualified
            && fields.is_empty()
            && condition.is_none()
            && filter.as_ref().is_none_or(|test| test.fields.is_empty())
        {
            return Self::Once(filter);
        }
        let tests = condition.cloned().map(Test::bind).into_iter().chain(filter).collect();
        Self::Rows { tests, fields: fields.into_iter().map(Field::from).collect() }
    }
}

pub struct BoundAction<T> {
    pub omitted: view::OmittedColumns,
    pub parent: Target,
    pub input: ActionInput,
    pub table: T,
    pub statement: BoundWrite,
}

pub struct Expansion<T> {
    pub actions: Vec<BoundAction<T>>,
    pub commands: Vec<Product<Target>>,
    pub replaces_original: bool,
}

impl<E> Rewriter<E> {
    fn event<C: Catalog<Error = E>>(
        &self,
        catalog: &C,
        table: &C::Table,
        statement: &BoundWrite,
        target: Target,
    ) -> Result<Event<Target, view::ScopedAction<C::Target>>, E> {
        let kind = statement.kind();
        let Source { mut relation, has_rules, views } = catalog.source(table)?;
        let mut rules = Vec::new();
        if has_rules {
            view::merge(&mut rules, catalog.rules(relation, kind)?, views, 0, statement).map_err(self.fail)?;
        }
        for (index, view) in views.iter().enumerate() {
            relation = view.relation();
            let layer = catalog.rules(relation, kind)?;
            view::merge(&mut rules, layer, views, index + 1, statement).map_err(self.fail)?;
        }
        Ok(Event { relation, target, kind, rules })
    }

    /// None means the normal single-write path. An empty command list
    /// means a rule suppressed the write and must not fall back to it.
    pub fn expand_rules<C: Catalog<Error = E>>(
        &self,
        catalog: &C,
        table: &C::Table,
        statement: &BoundWrite,
    ) -> Result<Option<Expansion<C::Table>>, E> {
        let event = self.event(catalog, table, statement, Target::Root)?;
        if event.rules.is_empty() {
            return Ok(None);
        }
        let mut actions: Vec<BoundAction<C::Table>> = Vec::new();
        let products = self.rewrite(Input::Write(Write {
            event,
            fire: &mut |&parent, condition, view::ScopedAction { mut action, omitted }| {
                let source = match parent {
                    Target::Root => statement,
                    Target::Action(index) => &actions[index].statement,
                };
                let input = ActionInput::bind(source, condition, action.filter.take(), &mut action.statement);
                let table = catalog.open(&mut action)?;
                let target = Target::Action(actions.len());
                let child = self.event(catalog, &table, &action.statement, target)?;
                actions.push(BoundAction { parent, input, table, omitted, statement: action.statement });
                Ok(child)
            },
        }))?;
        let commands: Vec<_> = products
            .into_iter()
            .map(|product| match product {
                crate::Product::Write(command) => command,
                _ => unreachable!("a write event produces only write commands"),
            })
            .collect();
        let replaces_original = !commands.iter().any(|command| command.target == Target::Root);
        Ok(Some(Expansion { actions, commands, replaces_original }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Failure;
    use query::{
        dml_rule::{NEW, OLD, TARGET},
        CatalogColumnId, ColumnIdentity, ColumnRef, DeleteRows, InsertValues, RelationIndex, Var,
    };

    const REWRITER: Rewriter<Failure> = Rewriter::new(|e| e);

    struct Layer(Oid, Expr);
    impl View for Layer {
        fn relation(&self) -> Oid {
            self.0
        }
        fn column(&self, id: u64) -> Option<&Expr> {
            (id == 1).then_some(&self.1)
        }
    }

    struct Table(Oid, Vec<Layer>);
    struct Rules;

    fn column(relation: RelationIndex, id: u64) -> Expr {
        Expr::Column(ColumnRef::Column(Var {
            relation,
            identity: ColumnIdentity::Catalog(CatalogColumnId(id)),
            column_type: Expr::Boolean(true).projection_column().unwrap(),
            width: Expr::BOOLEAN_WIDTH,
            generated: false,
        }))
    }

    fn insert() -> BoundWrite {
        BoundWrite::Insert(InsertValues { rows: vec![vec![]], on_conflict_do_nothing: false })
    }

    impl Catalog for Rules {
        type Table = Table;
        type Target = Oid;
        type View = Layer;
        type Error = Failure;

        fn source<'a>(&self, table: &'a Table) -> Result<Source<'a, Layer>, Failure> {
            Ok(Source { relation: table.0, has_rules: true, views: &table.1 })
        }

        fn rules(&self, relation: Oid, _: WriteKind) -> Result<Vec<DmlRule<Action>>, Failure> {
            let action = |id| Action { target: Oid(id), only: false, filter: None, statement: insert() };
            let rule = |instead, condition, actions| DmlRule { instead, condition, actions };
            Ok(match relation.0 {
                1 => vec![rule(false, None, vec![action(2), action(3)])],
                2 => vec![rule(false, None, vec![action(4)])],
                5 => vec![rule(true, None, vec![])],
                6 => vec![rule(true, None, vec![action(1)])],
                7 => vec![rule(true, Some(column(NEW, 1)), vec![action(4)])],
                _ => vec![],
            })
        }

        fn open(&self, action: &mut Action) -> Result<Table, Failure> {
            Ok(Table(action.target, vec![]))
        }
    }

    #[test]
    fn parent_links_are_independent_of_command_order() {
        let statement = BoundWrite::Delete(DeleteRows { filter: vec![] });
        let tree = REWRITER.expand_rules(&Rules, &Table(Oid(1), vec![]), &statement).ok().unwrap().unwrap();
        let parents: Vec<_> = tree.actions.iter().map(|a| (a.table.0, a.parent)).collect();
        assert_eq!(parents, [(Oid(2), Target::Root), (Oid(4), Target::Action(0)), (Oid(3), Target::Root)]);
        let order: Vec<_> = tree.commands.iter().map(|c| c.target).collect();
        assert_eq!(order, [Target::Action(0), Target::Action(1), Target::Action(2), Target::Root]);
        assert!(!tree.replaces_original);
    }

    #[test]
    fn nothing_is_distinct_from_no_matching_rules() {
        assert!(matches!(REWRITER.expand_rules(&Rules, &Table(Oid(4), vec![]), &insert()), Ok(None)));
        let tree = REWRITER.expand_rules(&Rules, &Table(Oid(5), vec![]), &insert()).ok().unwrap().unwrap();
        assert!(tree.replaces_original && tree.commands.is_empty());
    }

    #[test]
    fn view_redirect_reaches_the_base_rules_exactly_once() {
        let view = Table(Oid(1), vec![Layer(Oid(6), column(TARGET, 9))]);
        let tree = REWRITER.expand_rules(&Rules, &view, &insert()).ok().unwrap().unwrap();
        let order: Vec<_> = tree.actions.iter().map(|a| a.table.0).collect();
        assert_eq!(order, [Oid(1), Oid(2), Oid(4), Oid(3)]);
        assert!(tree.replaces_original);
        assert_eq!(tree.commands.iter().filter(|c| c.can_set_tag).count(), 1);
        assert!(tree.commands[0].can_set_tag);
    }

    #[test]
    fn nested_view_conditions_and_exclusions_use_the_same_base_image() {
        let view = |id| Table(Oid(4), vec![Layer(Oid(8), column(TARGET, 9)), Layer(Oid(7), column(TARGET, id))]);
        let statement = BoundWrite::Insert(InsertValues {
            rows: vec![vec![query::Assignment {
                column: CatalogColumnId(1),
                target_type: Expr::Boolean(true).return_type().clone(),
                value: query::AssignmentValue::Scalar(Expr::Boolean(true)),
            }]],
            on_conflict_do_nothing: false,
        });
        let tree = REWRITER.expand_rules(&Rules, &view(1), &statement).ok().unwrap().unwrap();
        let ActionInput::Rows { tests, .. } = &tree.actions[0].input else { panic!("expected row input") };
        for test in [&tests[0], &tree.commands[0].exclusions[0]] {
            assert!(!test.fields[0].old);
            assert!(test.fields[0].expr == column(TARGET, 9));
        }
        assert!(matches!(REWRITER.expand_rules(&Rules, &view(2), &statement), Err(Failure::InvalidViewColumn)));
    }

    #[test]
    fn only_dependent_actions_require_parent_rows() {
        let independent = ActionInput::bind(&insert(), None, Some(Expr::Boolean(false)), &mut insert());
        assert!(matches!(independent, ActionInput::Once(Some(_))));
        let dependent = ActionInput::bind(&insert(), None, Some(column(OLD, 1)), &mut insert());
        let ActionInput::Rows { tests, .. } = dependent else { panic!("expected OLD input") };
        assert!(tests[0].fields[0].old && tests[0].fields[0].expr == column(TARGET, 1));
        let qualified = ActionInput::bind(&insert(), Some(&Expr::Boolean(true)), None, &mut insert());
        assert!(matches!(qualified, ActionInput::Rows { .. }));
    }
}
