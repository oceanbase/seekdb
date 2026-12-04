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

use std::collections::VecDeque;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Context {
    Disabled,
    GeneratedColumn,
    FunctionIndex,
    CheckConstraint,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Function {
    Other,
    User,
    System,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Error<E> {
    Service(E),
    InvalidExpression,
    Allocation,
    GeneratedColumn,
    FunctionIndex,
    CheckConstraint,
}

pub(crate) trait ExpressionTree {
    type Handle: Copy;
    type Error;

    fn child_count(&self, expression: Self::Handle) -> Option<i64>;
    fn child(&self, expression: Self::Handle, slot: usize) -> Self::Handle;
}

pub(crate) trait DeterminismTree: ExpressionTree {
    fn function(&self, expression: Self::Handle) -> Function;
    fn system_function_is_impure(&self, expression: Self::Handle) -> Result<bool, Self::Error>;
}

pub(crate) trait GeneratedOperatorTree: ExpressionTree {
    fn is_system_function(&self, expression: Self::Handle) -> bool;
    fn operator_is_allowed(&mut self, expression: Self::Handle) -> Result<bool, Self::Error>;
}

fn walk_expression<T: ExpressionTree>(
    tree: &mut T,
    root: T::Handle,
    mut visit: impl FnMut(&mut T, T::Handle) -> Result<(), Error<T::Error>>,
) -> Result<(), Error<T::Error>> {
    use Error::{Allocation, InvalidExpression};

    let mut pending = VecDeque::new();
    pending.try_reserve(1).map_err(|_| Allocation)?;
    pending.push_back(root);
    while let Some(expression) = pending.pop_front() {
        let children = tree.child_count(expression).ok_or(InvalidExpression)?;
        visit(tree, expression)?;
        for slot in 0..children.max(0) as usize {
            pending.try_reserve(1).map_err(|_| Allocation)?;
            pending.push_back(tree.child(expression, slot));
        }
    }
    Ok(())
}

pub(crate) fn check_determinism<T: DeterminismTree>(
    tree: &mut T,
    root: T::Handle,
    context: Context,
) -> Result<(), Error<T::Error>> {
    use Error::{InvalidExpression, Service};

    if tree.child_count(root).is_none_or(|count| count < 0) {
        return Err(InvalidExpression);
    }
    walk_expression(tree, root, |tree, expression| {
        if context != Context::Disabled {
            match tree.function(expression) {
                Function::User => {
                    return Err(match context {
                        Context::CheckConstraint => Error::CheckConstraint,
                        _ => Error::GeneratedColumn,
                    });
                }
                Function::System
                    if tree
                        .system_function_is_impure(expression)
                        .map_err(Service)? =>
                {
                    return Err(match context {
                        Context::GeneratedColumn => Error::GeneratedColumn,
                        Context::FunctionIndex => Error::FunctionIndex,
                        Context::CheckConstraint => Error::CheckConstraint,
                        Context::Disabled => unreachable!(),
                    });
                }
                _ => {}
            }
        }
        Ok(())
    })
}

pub(crate) fn check_generated_operators<T: GeneratedOperatorTree>(
    tree: &mut T,
    root: T::Handle,
) -> Result<(), Error<T::Error>> {
    walk_expression(tree, root, |tree, expression| {
        if tree.is_system_function(expression)
            && !tree
                .operator_is_allowed(expression)
                .map_err(Error::Service)?
        {
            Err(Error::GeneratedColumn)
        } else {
            Ok(())
        }
    })
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    struct Tree {
        visited: RefCell<Vec<usize>>,
    }

    impl ExpressionTree for Tree {
        type Handle = usize;
        type Error = ();

        fn child_count(&self, expression: usize) -> Option<i64> {
            [Some(2), Some(1), Some(0), Some(0), None][expression]
        }

        fn child(&self, expression: usize, slot: usize) -> usize {
            match (expression, slot) {
                (0, 0) => 1,
                (0, 1) => 2,
                (1, 0) => 3,
                _ => unreachable!(),
            }
        }
    }

    impl DeterminismTree for Tree {
        fn function(&self, expression: usize) -> Function {
            self.visited.borrow_mut().push(expression);
            match expression {
                2 => Function::System,
                3 => Function::User,
                _ => Function::Other,
            }
        }

        fn system_function_is_impure(&self, _: usize) -> Result<bool, ()> {
            Ok(true)
        }
    }

    #[test]
    fn nearer_impure_function_is_reported_before_nested_user_function() {
        let mut tree = Tree {
            visited: RefCell::new(Vec::new()),
        };
        assert_eq!(
            check_determinism(&mut tree, 0, Context::FunctionIndex),
            Err(Error::FunctionIndex)
        );
        assert_eq!(*tree.visited.borrow(), [0, 1, 2]);
        tree.visited.borrow_mut().clear();
        assert_eq!(check_determinism(&mut tree, 0, Context::Disabled), Ok(()));
        assert!(tree.visited.borrow().is_empty());
        assert_eq!(
            check_determinism(&mut tree, 3, Context::FunctionIndex),
            Err(Error::GeneratedColumn)
        );
        assert_eq!(
            check_determinism(&mut tree, 3, Context::CheckConstraint),
            Err(Error::CheckConstraint)
        );
        assert_eq!(
            check_determinism(&mut tree, 4, Context::Disabled),
            Err(Error::InvalidExpression)
        );
    }
}

#[cfg(test)]
mod operator_tests {
    use super::*;

    #[derive(Default)]
    struct Tree {
        visited: Vec<usize>,
        reject: usize,
        fail: usize,
    }

    impl ExpressionTree for Tree {
        type Handle = usize;
        type Error = &'static str;

        fn child_count(&self, expression: usize) -> Option<i64> {
            [Some(2), Some(1), Some(0), Some(0), None][expression]
        }

        fn child(&self, expression: usize, slot: usize) -> usize {
            match (expression, slot) {
                (0, 0) => 1,
                (0, 1) => 2,
                (1, 0) => 3,
                _ => unreachable!(),
            }
        }
    }

    impl GeneratedOperatorTree for Tree {
        fn is_system_function(&self, expression: usize) -> bool {
            expression != 1
        }

        fn operator_is_allowed(&mut self, expression: usize) -> Result<bool, &'static str> {
            self.visited.push(expression);
            if expression == self.fail {
                Err("operator")
            } else {
                Ok(expression != self.reject)
            }
        }
    }

    #[test]
    fn generated_operators_stop_at_the_first_disallowed_node_in_breadth_first_order() {
        let mut tree = Tree {
            reject: 2,
            fail: 3,
            ..Tree::default()
        };
        assert_eq!(
            check_generated_operators(&mut tree, 0),
            Err(Error::GeneratedColumn)
        );
        assert_eq!(tree.visited, [0, 2]);

        tree.reject = 5;
        tree.visited.clear();
        assert_eq!(
            check_generated_operators(&mut tree, 0),
            Err(Error::Service("operator"))
        );
        assert_eq!(tree.visited, [0, 2, 3]);

        tree.visited.clear();
        assert_eq!(
            check_generated_operators(&mut tree, 4),
            Err(Error::InvalidExpression)
        );
        assert!(tree.visited.is_empty());
    }
}
