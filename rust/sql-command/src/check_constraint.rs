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

use sql_parser::{CheckConstraintSyntax, Node};

pub struct CheckConstraint<'a> {
    pub name: Box<[u8]>,
    pub generated: bool,
    pub enforced: bool,
    pub expression: &'a Node,
}

pub enum CheckError<E> {
    NameService(E),
    EmptyName,
    LongName,
    DuplicateName(Box<[u8]>),
}

impl<'a> CheckConstraint<'a> {
    pub fn bind<'n, E>(
        syntax: CheckConstraintSyntax<'a>,
        names: impl Iterator<Item = &'n [u8]> + Clone,
        mut generate_name: impl FnMut() -> Result<Box<[u8]>, E>,
    ) -> Result<Self, CheckError<E>> {
        let generated = syntax.name.is_none();
        let name = loop {
            let candidate = match syntax.name {
                Some(b"") => return Err(CheckError::EmptyName),
                Some(name) => Box::from(name),
                None => generate_name().map_err(CheckError::NameService)?,
            };
            if candidate.len() > 64 {
                return Err(CheckError::LongName);
            }
            if !names
                .clone()
                .any(|name| name.eq_ignore_ascii_case(&candidate))
            {
                break candidate;
            }
            if !generated {
                return Err(CheckError::DuplicateName(candidate));
            }
        };
        Ok(Self {
            name,
            generated,
            enforced: syntax.enforced,
            expression: syntax.expression,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sql_parser::{parse, ParseMode, SqlMode, StackBounds};

    #[test]
    fn generated_check_names_retry_until_distinct() {
        let parsed = parse(
            b"CREATE TABLE t (v INT, CHECK (v > 0) NOT ENFORCED)",
            SqlMode::default(),
            ParseMode::Sql,
            StackBounds {
                low: 0,
                high: usize::MAX,
            },
        )
        .unwrap_or_else(|_| panic!("invalid test SQL"));
        let table = parsed.root().create_table().unwrap();
        let syntax = table.elements[1].check_constraint().unwrap();
        let existing = [b"check_1".as_slice()];
        let mut candidates = [b"CHECK_1".as_slice(), b"check_2"].into_iter();
        let bound = CheckConstraint::bind(syntax, existing.into_iter(), || {
            candidates.next().map(Box::from).ok_or(())
        })
        .unwrap_or_else(|_| panic!("unused second name should bind"));
        assert_eq!(&*bound.name, b"check_2");
        assert!(bound.generated);
        assert!(!bound.enforced);
    }
}
