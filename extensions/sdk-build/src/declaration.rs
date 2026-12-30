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

//! Interpret the SQL annotation before emitting any guest bindings.
use crate::scalar::Scalar;
use syn::{ItemFn, LitStr, Token, parse_quote};

pub(super) struct Declaration {
    pub name: String,
    pub variants: Vec<(Option<Scalar>, String)>,
}

impl Declaration {
    pub(super) fn parse(function: &mut ItemFn) -> syn::Result<Option<Self>> {
        let Some(index) = function
            .attrs
            .iter()
            .position(|a| a.path().is_ident("sql_function"))
        else {
            return Ok(None);
        };
        let attr = function.attrs.remove(index);
        let mut name = None;
        let mut variants = Vec::new();
        let base = function.sig.ident.to_string().replace('_', "-");
        attr.parse_nested_meta(|meta| {
            if meta.path.is_ident("name") && name.is_none() {
                name = Some(meta.value()?.parse::<LitStr>()?.value());
                Ok(())
            } else if meta.path.is_ident("types") {
                meta.parse_nested_meta(|entry| {
                    let ty = entry
                        .path
                        .get_ident()
                        .ok_or_else(|| entry.error("expected scalar type"))?;
                    let scalar = Scalar::resolve(&parse_quote!(#ty), None)?;
                    let export = if entry.input.peek(Token![=]) {
                        entry.value()?.parse::<LitStr>()?.value()
                    } else {
                        format!("{base}-{ty}")
                    };
                    variants.push((Some(scalar), export));
                    Ok(())
                })
            } else {
                Err(meta.error("expected name or types"))
            }
        })?;
        let name = name.ok_or_else(|| syn::Error::new_spanned(&attr, "missing SQL name"))?;
        if !name.starts_with(|c: char| c.is_ascii_lowercase())
            || name.len() > 63
            || !name
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
        {
            return Err(syn::Error::new_spanned(attr, "invalid SQL function name"));
        }
        let generics = &function.sig.generics;
        if variants.is_empty() {
            if !generics.params.is_empty() {
                return Err(syn::Error::new_spanned(
                    attr,
                    "missing types for generic function",
                ));
            }
            variants.push((None, base));
        } else if generics.params.len() != 1 || !generics.type_params().any(|p| p.ident == "T") {
            return Err(syn::Error::new_spanned(
                attr,
                "types requires one type parameter T",
            ));
        }
        Ok(Some(Self { name, variants }))
    }
}
