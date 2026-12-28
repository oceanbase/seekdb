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

//! PostgreSQL internal "char" fields with a closed set of valid codes.
//! The row and index codecs retain the original single-byte payload.

use super::{Coercion, ColumnKind, Field, KeyPart, ProcedureKind, Volatility};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AggregateKind {
    Normal,
    OrderedSet,
    Hypothetical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AggregateFinalModify {
    ReadOnly,
    Shareable,
    ReadWrite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CastMethod {
    Function,
    Binary,
    InputOutput,
}

impl CastMethod {
    pub(crate) fn builtin(cast: &sql_types::postgres::routines::Cast) -> Self {
        cast.method.into()
    }
}

impl From<sql_types::postgres::routines::CastMethod> for CastMethod {
    fn from(method: sql_types::postgres::routines::CastMethod) -> Self {
        use sql_types::postgres::routines::CastMethod as Method;
        match method {
            Method::Function => Self::Function,
            Method::Binary => Self::Binary,
            Method::InputOutput => Self::InputOutput,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AccessMethodKind {
    Index,
    Table,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OperatorPurpose {
    Search,
    Order,
}

trait CatalogCode: Copy {
    fn code(self) -> u8;
    fn from_code(code: u8) -> Option<Self>;
}

// Use one mapping for both directions. The wire codes are independent
// of the Rust variant order, in particular the ordering of Coercion.
macro_rules! catalog_code {
    ($kind:ident { $($variant:ident => $byte:literal),+ $(,)? }) => {
        impl CatalogCode for $kind {
            fn code(self) -> u8 {
                match self { $(Self::$variant => $byte,)+ }
            }

            fn from_code(code: u8) -> Option<Self> {
                match code { $($byte => Some(Self::$variant),)+ _ => None }
            }
        }
    };
}

catalog_code!(Volatility { Immutable => b'i', Stable => b's', Volatile => b'v' });
catalog_code!(ProcedureKind {
    Function => b'f', Aggregate => b'a', Window => b'w', Procedure => b'p',
});
catalog_code!(AggregateKind { Normal => b'n', OrderedSet => b'o', Hypothetical => b'h' });
catalog_code!(AggregateFinalModify { ReadOnly => b'r', Shareable => b's', ReadWrite => b'w' });
catalog_code!(CastMethod { Function => b'f', Binary => b'b', InputOutput => b'i' });
catalog_code!(Coercion { Implicit => b'i', Assignment => b'a', Explicit => b'e' });
catalog_code!(AccessMethodKind { Index => b'i', Table => b't' });
catalog_code!(OperatorPurpose { Search => b's', Order => b'o' });

impl<T: CatalogCode> Field for T {
    const KIND: ColumnKind = String::KIND;

    fn heap_bytes(&self) -> usize {
        0
    }

    fn write_field(&self, row: &mut super::RowEncoder) -> super::Result<()> {
        row.push(Some(&[self.code()]))
    }

    fn parse(bytes: Option<&[u8]>) -> Option<Self> {
        let [code] = *bytes? else { return None };
        Self::from_code(code)
    }
}

impl KeyPart for OperatorPurpose {
    fn append_key(&self, out: &mut Vec<u8>, last: bool) {
        out.push(self.code());
        if !last {
            out.push(0);
        }
    }
}
