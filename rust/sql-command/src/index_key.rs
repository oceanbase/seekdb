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

use crate::index_definition::IndexFlavor;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Diagnostic {
    PrefixType,
    PrefixLength,
    GeneratedPrefix,
    TooLong,
    WrongColumn,
    MissingColumn,
    InvalidColumnId,
    FunctionalLob,
    FunctionalJson,
    Json,
    Collection,
}

pub(crate) fn check_prefix(
    length: i32,
    column_length: i32,
    string_class: bool,
    text_class: bool,
    generated: bool,
) -> Result<(), Diagnostic> {
    if generated {
        Err(Diagnostic::GeneratedPrefix)
    } else if length <= 0 {
        Ok(())
    } else if !string_class && !text_class {
        Err(Diagnostic::PrefixType)
    } else {
        check_prefix_bound(length, column_length)
    }
}

fn check_prefix_bound(length: i32, column_length: i32) -> Result<(), Diagnostic> {
    if length > column_length {
        Err(Diagnostic::PrefixLength)
    } else {
        Ok(())
    }
}

pub(crate) fn inline_admission(
    flavor: IndexFlavor,
    prefix: i32,
    column_length: i32,
    collection: bool,
    forbid_lob: bool,
    hidden: bool,
) -> Result<bool, Diagnostic> {
    check_prefix_bound(prefix, column_length)?;
    if collection && flavor != IndexFlavor::Vector {
        Err(Diagnostic::Collection)
    } else if forbid_lob && !matches!(flavor, IndexFlavor::Fulltext | IndexFlavor::Vector) {
        if hidden {
            Err(Diagnostic::FunctionalLob)
        } else if prefix <= 0 {
            Err(Diagnostic::WrongColumn)
        } else {
            Ok(false)
        }
    } else {
        Ok(true)
    }
}

pub(crate) struct InlineWidth {
    pub total: i64,
    pub limit: i64,
    pub bytes: i64,
    pub column_length: i32,
    pub prefix: i32,
    pub flavor: Option<IndexFlavor>,
}

pub(crate) fn inline_width(input: InlineWidth) -> Result<i64, Diagnostic> {
    let length = if input.prefix > 0 {
        let column_length = i128::from(input.column_length);
        check_prefix_bound(input.prefix, input.column_length)?;
        let scaled = i128::from(input.bytes) * i128::from(input.prefix) / column_length;
        scaled as i64
    } else {
        input.bytes
    };
    let total = match input.flavor {
        Some(_) => input.total.saturating_add(length),
        None => length,
    };
    if total > input.limit
        && !matches!(
            input.flavor,
            Some(IndexFlavor::Fulltext | IndexFlavor::Vector)
        )
    {
        Err(Diagnostic::TooLong)
    } else if length <= 0 {
        Err(Diagnostic::WrongColumn)
    } else {
        Ok(total)
    }
}

pub(crate) struct KeyMember {
    pub id_matches: bool,
    pub prefix: i32,
    pub functional: bool,
    pub text: bool,
    pub forbid_lob: bool,
    pub fulltext: bool,
    pub blob: bool,
    pub extension: bool,
    pub json: bool,
    pub array_component: bool,
    pub string: bool,
    pub string_lob: bool,
    pub vector: bool,
}

pub(crate) trait KeyCatalog {
    type Error;

    fn member(&self, slot: usize) -> Option<KeyMember>;
    fn byte_length(&self, slot: usize) -> Result<i64, Self::Error>;
}

pub(crate) struct KeyContext {
    pub columns: usize,
    pub byte_limit: i64,
    pub fulltext_bytes: i64,
    pub hybrid_vector: bool,
}

pub(crate) enum KeyError<E> {
    Service(E),
    Member { slot: usize, diagnostic: Diagnostic },
}

pub(crate) fn validate_key<C: KeyCatalog>(
    context: KeyContext,
    catalog: &C,
) -> Result<(), KeyError<C::Error>> {
    use Diagnostic::*;
    let mut total = 0i64;
    let mut measured_fulltext = false;
    for slot in 0..context.columns {
        let error = |diagnostic| KeyError::Member { slot, diagnostic };
        let member = catalog.member(slot).ok_or(error(MissingColumn))?;
        if !member.id_matches {
            return Err(error(InvalidColumnId));
        }
        let bytes = if member.prefix > 0 {
            i64::from(member.prefix)
        } else if member.functional && member.text {
            return Err(error(FunctionalLob));
        } else if (member.forbid_lob && !member.fulltext)
            || (member.blob && member.fulltext)
            || member.extension
        {
            return Err(error(WrongColumn));
        } else if member.json {
            if member.array_component {
                continue;
            }
            return Err(error(if member.functional {
                FunctionalJson
            } else {
                Json
            }));
        } else if !member.string {
            continue;
        } else if member.fulltext {
            let bytes = if measured_fulltext {
                0
            } else {
                context.fulltext_bytes
            };
            measured_fulltext = true;
            bytes
        } else if member.string_lob || context.hybrid_vector {
            0
        } else {
            let bytes = catalog.byte_length(slot).map_err(KeyError::Service)?;
            if bytes < 0 || (bytes == 0 && !member.vector) {
                return Err(error(WrongColumn));
            }
            bytes
        };
        total = total.saturating_add(bytes);
        if total > context.byte_limit {
            return Err(error(TooLong));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inline_width_counts_scaled_bytes_across_prefix_members() {
        let width = |total| InlineWidth {
            total,
            limit: 16384,
            bytes: 10000,
            column_length: 2500,
            prefix: 2048,
            flavor: Some(IndexFlavor::Normal),
        };
        assert_eq!(inline_width(width(8192)), Ok(16384));
        assert_eq!(inline_width(width(8193)), Err(Diagnostic::TooLong));
    }

    #[test]
    fn generated_prefix_keeps_the_diagnostic_of_each_validation_stage() {
        assert_eq!(
            inline_admission(IndexFlavor::Normal, 21, 20, false, false, false),
            Err(Diagnostic::PrefixLength)
        );
        assert_eq!(
            check_prefix(21, 20, true, false, true),
            Err(Diagnostic::GeneratedPrefix)
        );
    }

    #[test]
    fn materialized_key_charges_fulltext_width_once() {
        struct Fulltext;

        impl KeyCatalog for Fulltext {
            type Error = ();

            fn member(&self, _: usize) -> Option<KeyMember> {
                Some(KeyMember {
                    id_matches: true,
                    prefix: 0,
                    functional: false,
                    text: true,
                    forbid_lob: true,
                    fulltext: true,
                    blob: false,
                    extension: false,
                    json: false,
                    array_component: false,
                    string: true,
                    string_lob: false,
                    vector: false,
                })
            }

            fn byte_length(&self, _: usize) -> Result<i64, ()> {
                panic!("fulltext width comes from the catalog limit");
            }
        }

        let context = KeyContext {
            columns: 2,
            byte_limit: 20,
            fulltext_bytes: 20,
            hybrid_vector: false,
        };
        assert!(validate_key(context, &Fulltext).is_ok());
    }
}
