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

#[derive(Clone, Copy)]
pub enum Level {
    Partition,
    Subpartition,
}

pub enum Column<Dependencies> {
    PrimaryKey,
    Ordinary,
    Generated(Dependencies),
}

#[derive(Debug, PartialEq, Eq)]
pub enum CoverageError<E> {
    Read(E),
    MissingPrimaryKeyColumn,
}

pub fn validate_primary_key_coverage<E, Dependencies: IntoIterator<Item = u64>>(
    partitioned: bool,
    has_primary_key: bool,
    partition_keys: usize,
    subpartition_keys: usize,
    mut read_key: impl FnMut(Level, usize) -> Result<Column<Dependencies>, E>,
    mut primary_key_contains: impl FnMut(u64) -> Result<bool, E>,
) -> Result<(), CoverageError<E>> {
    if !partitioned || !has_primary_key {
        return Ok(());
    }
    for (level, count) in [
        (Level::Partition, partition_keys),
        (Level::Subpartition, subpartition_keys),
    ] {
        for slot in 0..count {
            match read_key(level, slot).map_err(CoverageError::Read)? {
                Column::PrimaryKey => (),
                Column::Ordinary => return Err(CoverageError::MissingPrimaryKeyColumn),
                Column::Generated(dependencies) => {
                    let mut dependencies = dependencies.into_iter().peekable();
                    if dependencies.peek().is_none() {
                        // A constant generated key completes this level's coverage check.
                        break;
                    }
                    for dependency in dependencies {
                        if !primary_key_contains(dependency).map_err(CoverageError::Read)? {
                            return Err(CoverageError::MissingPrimaryKeyColumn);
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

pub(crate) trait CreationPartitionChecks {
    type Error;

    fn primary_partition_key_count(&self) -> usize;
    fn generated_key(&self, slot: usize) -> Result<Option<u64>, Self::Error>;
    fn rebind_generated_key(&mut self, column_id: u64) -> Result<(), Self::Error>;
    fn check_primary_key_coverage(&mut self) -> Result<(), Self::Error>;
}

pub(crate) fn validate_creation_partition_keys<C: CreationPartitionChecks>(
    checks: &mut C,
) -> Result<(), C::Error> {
    for slot in 0..checks.primary_partition_key_count() {
        if let Some(column_id) = checks.generated_key(slot)? {
            checks.rebind_generated_key(column_id)?;
        }
    }
    checks.check_primary_key_coverage()
}

pub struct ImplicitKeyColumn {
    pub original_rowkey: bool,
    pub hidden: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ImplicitKeyError {
    MissingSchemaColumn,
    NoPrimaryKey,
}

pub fn bind_implicit_key(
    columns: impl IntoIterator<Item = Option<ImplicitKeyColumn>>,
    require_primary_key: bool,
) -> Result<Vec<usize>, ImplicitKeyError> {
    let mut slots = Vec::new();
    // KEY() follows schema column order, which can differ from the PRIMARY KEY clause.
    for (slot, column) in columns.into_iter().enumerate() {
        let column = column.ok_or(ImplicitKeyError::MissingSchemaColumn)?;
        if column.original_rowkey && !column.hidden {
            slots.push(slot);
        }
    }
    if slots.is_empty() && require_primary_key {
        Err(ImplicitKeyError::NoPrimaryKey)
    } else {
        Ok(slots)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn final_generated_partition_binding_precedes_coverage() {
        struct Checks {
            rebind: Vec<u64>,
            coverage: bool,
        }

        impl CreationPartitionChecks for Checks {
            type Error = &'static str;

            fn primary_partition_key_count(&self) -> usize {
                3
            }

            fn generated_key(&self, slot: usize) -> Result<Option<u64>, Self::Error> {
                Ok([None, Some(12), Some(14)][slot])
            }

            fn rebind_generated_key(&mut self, column_id: u64) -> Result<(), Self::Error> {
                self.rebind.push(column_id);
                Err("late generated dependency")
            }

            fn check_primary_key_coverage(&mut self) -> Result<(), Self::Error> {
                self.coverage = true;
                Err("missing primary-key dependency")
            }
        }

        let mut checks = Checks {
            rebind: vec![],
            coverage: false,
        };
        assert_eq!(
            validate_creation_partition_keys(&mut checks),
            Err("late generated dependency")
        );
        assert_eq!(checks.rebind, [12]);
        assert!(!checks.coverage);
    }

    #[test]
    fn implicit_key_preserves_schema_order_and_excludes_hidden_columns() {
        let column = |original_rowkey, hidden| {
            Some(ImplicitKeyColumn {
                original_rowkey,
                hidden,
            })
        };
        assert_eq!(
            bind_implicit_key(
                [
                    column(true, true),
                    column(true, false),
                    column(false, false),
                    column(true, false)
                ],
                true,
            ),
            Ok(vec![1, 3])
        );
        assert_eq!(
            bind_implicit_key([column(true, true)], true),
            Err(ImplicitKeyError::NoPrimaryKey)
        );
        assert_eq!(bind_implicit_key([column(true, true)], false), Ok(vec![]));
        assert_eq!(
            bind_implicit_key([None], true),
            Err(ImplicitKeyError::MissingSchemaColumn)
        );
    }

    #[test]
    fn constant_generated_key_finishes_only_its_own_level() {
        let result = validate_primary_key_coverage(
            true,
            true,
            2,
            1,
            |level, slot| match (level, slot) {
                (Level::Partition, 0) => Ok(Column::Generated([])),
                (Level::Partition, _) => Ok(Column::Ordinary),
                (Level::Subpartition, _) => Err("subpartition read"),
            },
            |_| panic!("constant generated keys have no dependencies"),
        );
        assert_eq!(result, Err(CoverageError::Read("subpartition read")));
    }
}
