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
    fn function(&self, expression: Self::Handle) -> Function;
    fn system_function_is_impure(&self, expression: Self::Handle) -> Result<bool, Self::Error>;
}

pub(crate) fn check_determinism<T: ExpressionTree>(
    tree: &T,
    root: T::Handle,
    context: Context,
) -> Result<(), Error<T::Error>> {
    use Error::{Allocation, InvalidExpression, Service};

    if tree.child_count(root).is_none_or(|count| count < 0) {
        return Err(InvalidExpression);
    }
    let mut pending = VecDeque::new();
    pending.try_reserve(1).map_err(|_| Allocation)?;
    pending.push_back(root);
    while let Some(expression) = pending.pop_front() {
        let children = tree.child_count(expression).ok_or(InvalidExpression)?;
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
        for slot in 0..children.max(0) as usize {
            pending.try_reserve(1).map_err(|_| Allocation)?;
            pending.push_back(tree.child(expression, slot));
        }
    }
    Ok(())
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
        let tree = Tree {
            visited: RefCell::new(Vec::new()),
        };
        assert_eq!(
            check_determinism(&tree, 0, Context::FunctionIndex),
            Err(Error::FunctionIndex)
        );
        assert_eq!(*tree.visited.borrow(), [0, 1, 2]);
        tree.visited.borrow_mut().clear();
        assert_eq!(check_determinism(&tree, 0, Context::Disabled), Ok(()));
        assert!(tree.visited.borrow().is_empty());
        assert_eq!(
            check_determinism(&tree, 3, Context::FunctionIndex),
            Err(Error::GeneratedColumn)
        );
        assert_eq!(
            check_determinism(&tree, 3, Context::CheckConstraint),
            Err(Error::CheckConstraint)
        );
        assert_eq!(
            check_determinism(&tree, 4, Context::Disabled),
            Err(Error::InvalidExpression)
        );
    }
}
