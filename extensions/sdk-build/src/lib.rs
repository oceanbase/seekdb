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

//! Generate a strict, immutable scalar component from annotated Rust functions.
mod declaration;
mod scalar;

use declaration::Declaration;
use quote::{format_ident, quote};
use scalar::Scalar;
use std::{collections::HashSet, env, fs, path::PathBuf};
use syn::{FnArg, Item, ItemFn, Pat, ReturnType, parse_quote};

/// Run from a component's build.rs. SQL is a checked-in packaging artifact.
/// Guest bindings and WIT only live in Cargo's output directory.
pub fn generate(
    world: &str,
    source: &str,
    install_sql: &str,
) -> Result<(), Box<dyn std::error::Error>> {
    println!("cargo::rerun-if-changed={source}");
    println!("cargo::rerun-if-changed={install_sql}");
    println!("cargo::rerun-if-env-changed=WASM_UPDATE_SQL");
    let mut file = syn::parse_file(&fs::read_to_string(source)?)?;
    let mut output = Bindings::default();
    for item in &mut file.items {
        if let Item::Fn(function) = item
            && let Some(decl) = Declaration::parse(function)?
        {
            for (scalar, export) in decl.variants {
                output.emit(function, &decl.name, &export, scalar.as_ref())?;
            }
        }
    }
    if output.methods.is_empty() {
        return Err("no #[sql_function] declarations found".into());
    }
    let dir = PathBuf::from(env::var_os("OUT_DIR").ok_or("missing OUT_DIR")?);
    let wit = format!(
        "package example:{world};\n\nworld {world} {{\n{}}}\n",
        output.wit
    );
    let methods = output.methods;
    let guest: syn::File = parse_quote! {
        #file
        wit_bindgen::generate!({ world: #world, inline: #wit });
        struct Component;
        impl Guest for Component { #(#methods)* }
        export!(Component);
    };
    fs::write(dir.join("component.wit"), wit)?;
    fs::write(dir.join("component.rs"), prettyplease::unparse(&guest))?;
    let sql = output.sql.join("\n");
    let existing = match fs::read_to_string(install_sql) {
        Ok(contents) => Some(contents),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e.into()),
    };
    if existing.as_ref() != Some(&sql) {
        if env::var("WASM_UPDATE_SQL").as_deref() != Ok("1") {
            return Err(format!("{install_sql} is stale. Rebuild with WASM_UPDATE_SQL=1").into());
        }
        fs::write(install_sql, sql)?;
    }
    Ok(())
}

#[derive(Default)]
struct Bindings {
    signatures: HashSet<(String, Vec<&'static str>)>,
    exports: HashSet<String>,
    sql: Vec<String>,
    wit: String,
    methods: Vec<syn::ImplItemFn>,
}

impl Bindings {
    fn emit(
        &mut self,
        function: &ItemFn,
        name: &str,
        export: &str,
        generic: Option<&Scalar>,
    ) -> syn::Result<()> {
        let sig = &function.sig;
        let ident = &sig.ident;
        if !export.split('-').all(|part| {
            part.starts_with(|c: char| c.is_ascii_lowercase())
                && part
                    .bytes()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        }) {
            return Err(syn::Error::new_spanned(
                ident,
                format!("invalid WIT export {export}"),
            ));
        }
        let mut sql = Vec::new();
        let mut wit = Vec::new();
        let mut params = Vec::new();
        let mut args = Vec::new();
        for input in &sig.inputs {
            let FnArg::Typed(arg) = input else {
                return Err(syn::Error::new_spanned(input, "expected a scalar argument"));
            };
            let Pat::Ident(pat) = &*arg.pat else {
                return Err(syn::Error::new_spanned(input, "expected a named argument"));
            };
            let arg_name = &pat.ident;
            let scalar = Scalar::resolve(&arg.ty, generic)?;
            let ty = scalar.rust;
            sql.push(scalar.sql);
            wit.push(format!(
                "{}: {}",
                arg_name.to_string().replace('_', "-"),
                scalar.wit
            ));
            params.push(quote!(#arg_name: #ty));
            args.push(arg_name);
        }
        let ReturnType::Type(_, result) = &sig.output else {
            return Err(syn::Error::new_spanned(
                ident,
                "expected a scalar return type",
            ));
        };
        let result = Scalar::resolve(result, generic)?;
        let inputs = sql.join(", ");
        if !self.signatures.insert((name.into(), sql)) {
            return Err(syn::Error::new_spanned(
                ident,
                format!("duplicate SQL signature {name}({inputs})"),
            ));
        }
        if !self.exports.insert(export.into()) {
            return Err(syn::Error::new_spanned(
                ident,
                format!("duplicate WIT export {export}"),
            ));
        }
        self.sql.push(format!(
            "CREATE FUNCTION {name}({inputs}) RETURNS {}\n\
             AS 'MODULE_PATHNAME', '{export}' LANGUAGE WASM IMMUTABLE STRICT;\n",
            result.sql
        ));
        self.wit.push_str(&format!(
            "    export {export}: func({}) -> {};\n",
            wit.join(", "),
            result.wit
        ));
        let method = format_ident!("{}", export.replace('-', "_"));
        let ret = result.rust;
        self.methods.push(parse_quote! {
            fn #method(#(#params),*) -> #ret { self::#ident(#(#args),*) }
        });
        Ok(())
    }
}
