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

use sql_error::{Diagnostic, SqlState};

#[derive(Clone, Copy)]
pub(super) enum Fetch {
    First,
    CheckMany,
    Dynamic,
}

#[derive(Clone, Copy)]
pub(super) enum Destination<'a> {
    Expression(Option<&'a str>),
    Subscript,
    Row(&'a [bool]),
    Into {
        strict: bool,
        print: bool,
        fetch: Fetch,
    },
    Perform,
}

pub(super) fn check_subscript(
    resolver: catalog::Resolver<'_, '_>,
    ty: catalog::Oid,
) -> error::Result<()> {
    use sql_types::postgres::{routines::Coercion, Oid};
    if ty == Oid::INT4
        || resolver
            .cast(ty, Oid::INT4)?
            .is_some_and(|cast| cast.context <= Coercion::Assignment)
    {
        return Ok(());
    }
    Err(Diagnostic::error(
        SqlState::DATATYPE_MISMATCH,
        "array subscript must have type integer",
    )
    .into())
}

impl Destination<'_> {
    pub(super) fn demand(self) -> crate::session::spi::Demand {
        use crate::session::spi::Demand;
        match self {
            Self::Perform => Demand::Discard,
            Self::Into { fetch: Fetch::Dynamic, .. } => Demand::All,
            Self::Into { strict: false, fetch: Fetch::First, .. } => Demand::First,
            _ => Demand::CheckMany,
        }
    }
}

pub(super) fn too_many_rows() -> Diagnostic {
    let mut error = Diagnostic::error(SqlState::TOO_MANY_ROWS, "query returned more than one row");
    error.hint = Some("Make sure the query returns a single row, or use LIMIT 1.".into());
    error
}

pub(super) fn check_cardinality(destination: Destination<'_>, count: u64) -> error::Result<()> {
    match destination {
        Destination::Expression(_) | Destination::Row(_) | Destination::Subscript if count > 1 => {
            return Err(Diagnostic::error(
                SqlState::CARDINALITY_VIOLATION,
                "query returned more than one row",
            )
            .into());
        }
        Destination::Into { strict: true, .. } if count == 0 => {
            return Err(
                Diagnostic::error(SqlState::NO_DATA_FOUND, "query returned no rows").into(),
            );
        }
        Destination::Into {
            strict: true,
            fetch,
            ..
        } if count > 1 => {
            let mut error = too_many_rows();
            if matches!(fetch, Fetch::Dynamic) {
                error.hint = None;
            }
            return Err(error.into());
        }
        _ => {}
    }
    Ok(())
}
