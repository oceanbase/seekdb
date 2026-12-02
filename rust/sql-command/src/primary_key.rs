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

pub(crate) struct TypeFacts {
    pub forbid_lob: bool,
    pub extension: bool,
    pub json: bool,
    pub geometry: bool,
    pub collection: bool,
    pub generated: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Diagnostic {
    WrongType,
    Json,
    Spatial,
    Generated,
    Duplicate,
    TooMany,
    TooLong,
    WrongLength,
    Nullable,
}

fn column_type(facts: TypeFacts) -> Result<(), Diagnostic> {
    if facts.forbid_lob || facts.extension {
        Err(Diagnostic::WrongType)
    } else if facts.json {
        Err(Diagnostic::Json)
    } else if facts.geometry {
        Err(Diagnostic::Spatial)
    } else if facts.collection {
        Err(Diagnostic::WrongType)
    } else if facts.generated {
        Err(Diagnostic::Generated)
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Layout {
    Index,
    Heap,
}

pub(crate) struct Context {
    pub members: usize,
    pub rowkeys: usize,
    pub max_columns: usize,
    pub max_bytes: i64,
    pub layout: Layout,
}

pub(crate) struct Member {
    pub id: u64,
    pub column_type: TypeFacts,
    pub already_rowkey: bool,
    pub string: bool,
    pub string_lob: bool,
}

pub(crate) enum Error<E> {
    Service(E),
    Member { slot: usize, diagnostic: Diagnostic },
}

pub(crate) trait Writer {
    type Error;

    fn member(&self, slot: usize) -> Result<Member, Self::Error>;
    fn install(
        &mut self,
        id: u64,
        position: Option<usize>,
        measure: bool,
    ) -> Result<i64, Self::Error>;
    fn finish_member(&mut self, id: u64, record_rowkey: bool) -> Result<bool, Self::Error>;
    fn apply_options(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn apply<W: Writer>(ctx: Context, writer: &mut W) -> Result<(), Error<W::Error>> {
    use Diagnostic::*;
    use Error::Service;

    let index = matches!(ctx.layout, Layout::Index);
    let mut key_bytes = 0i64;
    for slot in 0..ctx.members {
        let error = |diagnostic| Error::Member { slot, diagnostic };
        let member = writer.member(slot).map_err(Service)?;
        column_type(member.column_type).map_err(error)?;
        let rowkeys = ctx.rowkeys + slot;
        if index && member.already_rowkey {
            return Err(error(Duplicate));
        }
        if (index && rowkeys == ctx.max_columns) || (!index && ctx.members > ctx.max_columns) {
            return Err(error(TooMany));
        }

        let measure = member.string && (index || !member.string_lob);
        let bytes = writer
            .install(member.id, index.then_some(rowkeys + 1), measure)
            .map_err(Service)?;
        if measure {
            if index {
                if bytes <= 0 {
                    return Err(error(WrongLength));
                }
                if !member.string_lob {
                    key_bytes = key_bytes.saturating_add(bytes);
                }
            } else {
                key_bytes = bytes;
            }
            if key_bytes > ctx.max_bytes {
                return Err(error(TooLong));
            }
            if !index && key_bytes <= 0 {
                return Err(error(WrongLength));
            }
        }
        if writer.finish_member(member.id, index).map_err(Service)? {
            return Err(error(Nullable));
        }
    }
    writer.apply_options().map_err(Service)
}

#[derive(Clone, Copy)]
pub(crate) enum AlterAction {
    Add,
    Replace,
    Drop,
    DropForReplacement,
    DropInCompound,
}

pub(crate) struct AlterContext {
    pub with_primary: bool,
    pub without_primary: bool,
    pub heap: bool,
    pub implicit_partition_key: bool,
    pub max_columns: usize,
}

pub(crate) struct AlterMember {
    pub column_type: TypeFacts,
    pub duplicate: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AlterDiagnostic {
    AlreadyExists,
    MissingPrimary,
    HeapDrop,
    ImplicitPartitionKey,
    CompoundDrop,
    VectorExtraInfo,
    MissingColumn,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum AlterError<E> {
    Service(E),
    Operation(AlterDiagnostic),
    Column(Diagnostic),
}

pub(crate) trait AlterWriter {
    type Error;

    fn has_vector_extra_info(&self) -> Result<bool, Self::Error>;
    fn begin_key(&mut self, replace: bool) -> Result<(), Self::Error>;
    fn prepare_member(&mut self, name: &[u8]) -> Result<Option<AlterMember>, Self::Error>;
    fn append_member(&mut self) -> Result<(), Self::Error>;
    fn submit_key(&mut self) -> Result<(), Self::Error>;
    fn drop_key(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn alter<'a, W: AlterWriter>(
    context: AlterContext,
    action: AlterAction,
    names: impl ExactSizeIterator<Item = &'a [u8]>,
    writer: &mut W,
) -> Result<(), AlterError<W::Error>> {
    use AlterAction::*;
    use AlterDiagnostic::*;
    use AlterError::{Column, Operation, Service};

    match action {
        Add if context.with_primary => return Err(Operation(AlreadyExists)),
        Replace if context.without_primary => return Err(Operation(MissingPrimary)),
        Replace if writer.has_vector_extra_info().map_err(Service)? => {
            return Err(Operation(VectorExtraInfo));
        }
        Add | Replace => {}
        _ if context.heap => return Err(Operation(HeapDrop)),
        _ if context.without_primary => return Err(Operation(MissingPrimary)),
        _ if context.implicit_partition_key => return Err(Operation(ImplicitPartitionKey)),
        DropInCompound => return Err(Operation(CompoundDrop)),
        DropForReplacement => return Ok(()),
        Drop => return writer.drop_key().map_err(Service),
    }

    writer
        .begin_key(matches!(action, Replace))
        .map_err(Service)?;
    if names.len() > context.max_columns {
        return Err(Column(Diagnostic::TooMany));
    }
    for name in names {
        let member = writer
            .prepare_member(name)
            .map_err(Service)?
            .ok_or(Operation(MissingColumn))?;
        column_type(member.column_type).map_err(Column)?;
        if member.duplicate {
            return Err(Column(Diagnostic::Duplicate));
        }
        writer.append_member().map_err(Service)?;
    }
    writer.submit_key().map_err(Service)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alter_primary_admission_precedes_column_binding() {
        struct Table;
        impl AlterWriter for Table {
            type Error = ();

            fn has_vector_extra_info(&self) -> Result<bool, ()> {
                Ok(true)
            }
            fn begin_key(&mut self, _: bool) -> Result<(), ()> {
                panic!("a rejected operation must not allocate a key")
            }
            fn prepare_member(&mut self, _: &[u8]) -> Result<Option<AlterMember>, ()> {
                unreachable!()
            }
            fn append_member(&mut self) -> Result<(), ()> {
                unreachable!()
            }
            fn submit_key(&mut self) -> Result<(), ()> {
                unreachable!()
            }
            fn drop_key(&mut self) -> Result<(), ()> {
                panic!("a rejected operation must not drop the current key")
            }
        }

        let existing_key = || AlterContext {
            with_primary: true,
            without_primary: false,
            heap: false,
            implicit_partition_key: true,
            max_columns: 64,
        };
        let missing_column = [b"absent".as_slice()];
        for (action, expected) in [
            (AlterAction::Add, AlterDiagnostic::AlreadyExists),
            (AlterAction::Replace, AlterDiagnostic::VectorExtraInfo),
            (
                AlterAction::DropInCompound,
                AlterDiagnostic::ImplicitPartitionKey,
            ),
        ] {
            assert_eq!(
                alter(
                    existing_key(),
                    action,
                    missing_column.into_iter(),
                    &mut Table
                ),
                Err(AlterError::Operation(expected))
            );
        }
    }

    #[test]
    fn declared_index_key_checks_total_bytes_before_finishing_a_column() {
        struct Key {
            finished: Vec<u64>,
        }
        impl Writer for Key {
            type Error = ();
            fn member(&self, slot: usize) -> Result<Member, ()> {
                Ok(Member {
                    id: slot as u64,
                    column_type: TypeFacts {
                        forbid_lob: false,
                        extension: false,
                        json: false,
                        geometry: false,
                        collection: false,
                        generated: false,
                    },
                    already_rowkey: false,
                    string: true,
                    string_lob: false,
                })
            }
            fn install(
                &mut self,
                _id: u64,
                _position: Option<usize>,
                _measure: bool,
            ) -> Result<i64, ()> {
                Ok(10)
            }
            fn finish_member(&mut self, id: u64, _record_rowkey: bool) -> Result<bool, ()> {
                self.finished.push(id);
                Ok(id == 1)
            }
            fn apply_options(&mut self) -> Result<(), ()> {
                panic!("the second column must fail")
            }
        }
        let mut key = Key { finished: vec![] };
        let context = Context {
            members: 2,
            rowkeys: 0,
            max_columns: 64,
            max_bytes: 19,
            layout: Layout::Index,
        };
        assert!(matches!(
            apply(context, &mut key),
            Err(Error::Member {
                slot: 1,
                diagnostic: Diagnostic::TooLong
            })
        ));
        assert_eq!(key.finished, [0]);
    }
}
