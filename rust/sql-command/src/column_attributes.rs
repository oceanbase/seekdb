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

use crate::check_constraint::{CheckConstraint, CheckError};
use crate::storage_chunk::{self, Limits};
use sql_parser::{Node, NodeKind};

#[derive(Clone, Copy)]
pub(crate) enum Storage {
    Text,
    Json,
    Geometry,
    Collection,
    Other,
}

pub(crate) struct Capabilities {
    pub storage: Storage,
    pub forbid_lob_key: bool,
    pub udt: bool,
    pub default_timestamp: bool,
    pub update_timestamp: bool,
    pub scale: i16,
    pub numeric_auto_increment: bool,
    pub skip_index_forbidden: bool,
    pub skip_sum_supported: bool,
    pub collation_supported: bool,
    pub chunk_limits: Limits,
}

pub(crate) struct InitialState {
    pub nullable: bool,
    pub auto_increment: bool,
    pub skip_sum: bool,
}

fn admits_skip_index(forbidden: bool, sum: bool, sum_supported: bool) -> bool {
    !forbidden && (!sum || sum_supported)
}

pub(crate) enum SkipIndexColumn {
    Unindexed,
    Indexed {
        virtual_generated: bool,
        forbidden: bool,
        sum: bool,
        sum_supported: bool,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SkipIndexError<E> {
    MissingColumn,
    VirtualColumn,
    InvalidType,
    SizeLimit,
    Storage(E),
}

pub(crate) fn validate_skip_indexes<E>(
    columns: impl IntoIterator<Item = Option<SkipIndexColumn>>,
    size_limit: u64,
    mut storage_size: impl FnMut(usize) -> Result<u64, E>,
) -> Result<(), SkipIndexError<E>> {
    let mut remaining = size_limit;
    for (slot, column) in columns.into_iter().enumerate() {
        let SkipIndexColumn::Indexed {
            virtual_generated,
            forbidden,
            sum,
            sum_supported,
        } = column.ok_or(SkipIndexError::MissingColumn)?
        else {
            continue;
        };
        if virtual_generated {
            return Err(SkipIndexError::VirtualColumn);
        }
        if !admits_skip_index(forbidden, sum, sum_supported) {
            return Err(SkipIndexError::InvalidType);
        }
        let size = storage_size(slot).map_err(SkipIndexError::Storage)?;
        remaining = remaining.checked_sub(size).ok_or(SkipIndexError::SizeLimit)?;
    }
    Ok(())
}

pub(crate) struct DefaultValue {
    pub null: bool,
    pub timestamp_scale: Option<i16>,
}

pub(crate) enum Error<E> {
    Service(E),
    Check(CheckError<E>),
    InvalidCheck,
    WrongKey,
    JsonKey,
    SpatialKey,
    InvalidDefault,
    LobDefault,
    InvalidSyntax,
    ColumnSpec,
    OnUpdate,
    InvalidSrid,
    Chunk(storage_chunk::Error),
    SkipIndex,
    AmbiguousNullability,
    GeneratedPrimaryKey,
    GeneratedCheckOnAlter,
}

pub(crate) enum Action<'a> {
    Null { nullable: bool },
    NotNull,
    PrimaryKey,
    Unique,
    AutoIncrement,
    Comment(&'a [u8]),
    OnUpdate,
    Srid(u64),
    Chunk(u64),
    SkipIndex { min_max: bool, sum: bool },
    Collation(&'a [u8]),
    PublishDefault,
    PublishChecks,
    RequireValue,
}

pub(crate) trait ColumnWriter {
    type Error;
    fn apply(&mut self, action: Action<'_>) -> Result<(), Self::Error>;
    fn prepare_default(&mut self, syntax: &Node) -> Result<DefaultValue, Self::Error>;
    fn stored_default_is_null(&self) -> bool;
    fn existing_check_names(&self) -> Result<Vec<Box<[u8]>>, Self::Error>;
    fn generate_check_name(&mut self) -> Result<Box<[u8]>, Self::Error>;
    fn apply_check(&mut self, check: &CheckConstraint<'_>) -> Result<(), Self::Error>;
}

fn apply_check<E>(attribute: &Node, writer: &mut impl ColumnWriter<Error = E>) -> Result<(), Error<E>> {
    let syntax = attribute.check_constraint().ok_or(Error::InvalidCheck)?;
    let names = writer.existing_check_names().map_err(Error::Service)?;
    let check = CheckConstraint::bind(syntax, names.iter().map(Box::as_ref), || {
        writer.generate_check_name()
    }).map_err(Error::Check)?;
    writer.apply_check(&check).map_err(Error::Service)
}

pub(crate) fn apply_generated<E>(
    attributes: &[Node],
    create: bool,
    writer: &mut impl ColumnWriter<Error = E>,
) -> Result<(), Error<E>> {
    let mut nullable = false;
    let mut required = false;
    for attribute in attributes {
        let action = match attribute.kind() {
            NodeKind::Nullable => {
                nullable = true;
                Action::Null { nullable: true }
            }
            NodeKind::NotNull => {
                required = true;
                Action::NotNull
            }
            NodeKind::UniqueKey => Action::Unique,
            NodeKind::ColumnPrimaryKey => return Err(Error::GeneratedPrimaryKey),
            NodeKind::ColumnComment => Action::Comment(attribute.column_comment().unwrap_or_default()),
            NodeKind::CheckConstraint if create => {
                apply_check(attribute, writer)?;
                continue;
            }
            NodeKind::CheckConstraint => return Err(Error::GeneratedCheckOnAlter),
            NodeKind::Srid => Action::Srid(attribute.declared_srid().ok_or(Error::InvalidSrid)?),
            NodeKind::ColumnVisible | NodeKind::ColumnInvisible => continue,
            _ => return Err(Error::InvalidSyntax),
        };
        writer.apply(action).map_err(Error::Service)?;
    }
    if nullable && required {
        return Err(Error::AmbiguousNullability);
    }
    Ok(())
}

pub(crate) fn bind<E>(
    attributes: &[Node],
    column: Capabilities,
    initial: InitialState,
    writer: &mut impl ColumnWriter<Error = E>,
) -> Result<(), Error<E>> {
    if attributes.is_empty() {
        return Ok(());
    }
    let mut nullable = initial.nullable;
    let mut auto_increment = initial.auto_increment;
    let mut skip_sum = initial.skip_sum;
    let mut primary = false;
    let mut explicit_null = false;
    let mut explicit_not_null = false;
    let mut has_default = false;
    for attribute in attributes {
        let action = match attribute.kind() {
            NodeKind::Nullable => {
                explicit_null = true;
                nullable = !primary;
                Action::Null { nullable }
            }
            NodeKind::NotNull => {
                explicit_not_null = true;
                nullable = false;
                Action::NotNull
            }
            NodeKind::ColumnPrimaryKey | NodeKind::UniqueKey => {
                if matches!(column.storage, Storage::Collection)
                    || column.forbid_lob_key
                    || column.udt
                {
                    return Err(Error::WrongKey);
                }
                match column.storage {
                    Storage::Json => return Err(Error::JsonKey),
                    Storage::Geometry => return Err(Error::SpatialKey),
                    _ => (),
                }
                if attribute.kind() == NodeKind::ColumnPrimaryKey {
                    primary = true;
                    nullable = false;
                    Action::PrimaryKey
                } else {
                    Action::Unique
                }
            }
            NodeKind::ColumnDefault => {
                let value = writer.prepare_default(attribute).map_err(Error::Service)?;
                if let Some(scale) = value.timestamp_scale {
                    if !column.default_timestamp || scale != column.scale {
                        return Err(Error::InvalidDefault);
                    }
                }
                if !value.null {
                    match column.storage {
                        Storage::Text => return Err(Error::InvalidDefault),
                        Storage::Json | Storage::Geometry | Storage::Collection => {
                            return Err(Error::LobDefault);
                        }
                        Storage::Other => (),
                    }
                }
                // The parser keeps the last DEFAULT declaration.
                has_default = true;
                Action::PublishDefault
            }
            NodeKind::AutoIncrement => {
                if matches!(
                    column.storage,
                    Storage::Text | Storage::Json | Storage::Geometry
                ) {
                    return Err(Error::ColumnSpec);
                }
                auto_increment = true;
                Action::AutoIncrement
            }
            NodeKind::ColumnComment => {
                Action::Comment(attribute.column_comment().unwrap_or_default())
            }
            NodeKind::OnUpdate => {
                if !column.update_timestamp
                    || attribute.column_timestamp_update_scale() != Some(column.scale)
                {
                    return Err(Error::OnUpdate);
                }
                Action::OnUpdate
            }
            NodeKind::CheckConstraint => {
                apply_check(attribute, writer)?;
                continue;
            }
            NodeKind::Srid => Action::Srid(attribute.declared_srid().ok_or(Error::InvalidSrid)?),
            NodeKind::StorageChunk => {
                if !matches!(column.storage, Storage::Json) {
                    return Err(Error::Chunk(storage_chunk::Error::JsonRequired));
                }
                Action::Chunk(
                    storage_chunk::bind_chunk(attribute, column.chunk_limits)
                        .map_err(Error::Chunk)?,
                )
            }
            NodeKind::ColumnSkipIndex => {
                let (min_max, sum) = attribute
                    .declared_skip_index()
                    .expect("skip index attribute");
                // A nonempty declaration validates the previous SUM state.
                if (min_max || sum)
                    && !admits_skip_index(
                        column.skip_index_forbidden,
                        skip_sum,
                        column.skip_sum_supported,
                    )
                {
                    return Err(Error::SkipIndex);
                }
                skip_sum = sum;
                Action::SkipIndex { min_max, sum }
            }
            NodeKind::Collation if column.collation_supported => {
                Action::Collation(attribute.as_text())
            }
            NodeKind::Collation | NodeKind::ColumnVisible | NodeKind::ColumnInvisible => continue,
            _ => return Err(Error::InvalidSyntax),
        };
        writer.apply(action).map_err(Error::Service)?;
    }
    writer
        .apply(Action::PublishChecks)
        .map_err(Error::Service)?;
    let null_default = writer.stored_default_is_null();
    if has_default && null_default && !nullable {
        return Err(Error::InvalidDefault);
    }
    if explicit_null && explicit_not_null {
        return Err(Error::AmbiguousNullability);
    }
    if auto_increment {
        if !null_default {
            return Err(Error::InvalidDefault);
        }
        if !column.numeric_auto_increment {
            return Err(Error::ColumnSpec);
        }
        writer.apply(Action::RequireValue).map_err(Error::Service)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{validate_skip_indexes, SkipIndexColumn, SkipIndexError};

    #[test]
    fn skip_index_size_budget_stops_before_later_columns() {
        let columns = || [
            Some(SkipIndexColumn::Unindexed),
            Some(SkipIndexColumn::Indexed {
                virtual_generated: false,
                forbidden: false,
                sum: false,
                sum_supported: false,
            }),
        ];
        let limit = 1024;
        let storage_size = |slot| {
            assert_eq!(slot, 1);
            Ok::<_, ()>(1024)
        };
        assert_eq!(validate_skip_indexes(columns(), limit, storage_size), Ok(()));
        assert_eq!(
            validate_skip_indexes(
                columns().into_iter().chain([None]),
                limit - 1,
                storage_size,
            ),
            Err(SkipIndexError::SizeLimit),
        );
    }

    #[test]
    fn skip_index_shape_is_checked_before_storage_size() {
        let column = |virtual_generated| Some(SkipIndexColumn::Indexed {
            virtual_generated,
            forbidden: false,
            sum: true,
            sum_supported: false,
        });
        let storage_size = |_| -> Result<u64, ()> { panic!("invalid index requested a size") };
        assert_eq!(
            validate_skip_indexes([column(true)], 1024, storage_size),
            Err(SkipIndexError::VirtualColumn),
        );
        assert_eq!(
            validate_skip_indexes([column(false)], 1024, storage_size),
            Err(SkipIndexError::InvalidType),
        );
    }
}
