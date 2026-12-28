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

//! Each supported Rust type has one SQL spelling and one component ABI type.
use syn::{Type, TypePath, parse_quote};

#[derive(Clone)]
pub(super) struct Scalar {
    pub rust: Type,
    pub sql: &'static str,
    pub wit: &'static str,
}

impl Scalar {
    pub fn resolve(ty: &Type, generic: Option<&Self>) -> syn::Result<Self> {
        if let Type::Path(TypePath { path, .. }) = ty
            && path.is_ident("T")
            && let Some(concrete) = generic
        {
            return Ok(concrete.clone());
        }
        let (sql, wit) = match ty {
            t if *t == parse_quote!(i32) => ("int4", "s32"),
            t if *t == parse_quote!(i64) => ("int8", "s64"),
            t if *t == parse_quote!(f32) => ("float4", "f32"),
            t if *t == parse_quote!(f64) => ("float8", "f64"),
            t if *t == parse_quote!(bool) => ("boolean", "bool"),
            t if *t == parse_quote!(String) => ("text", "string"),
            t if *t == parse_quote!(Vec<u8>) => ("bytea", "list<u8>"),
            _ => return Err(syn::Error::new_spanned(ty, "unsupported Wasm scalar type")),
        };
        Ok(Self {
            rust: ty.clone(),
            sql,
            wit,
        })
    }
}
