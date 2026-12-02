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

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum IndexPartitionDiagnostic {
    LocalIndex,
    NonGlobalSchema,
    Subpartitions,
    InvalidStorage,
    RangePrefix,
    RangeGenerated,
    MissingIndexColumn,
}

pub(crate) fn validate_index_partition_scope(
    global: bool,
    global_schema: bool,
) -> Result<(), IndexPartitionDiagnostic> {
    if !global {
        Err(IndexPartitionDiagnostic::LocalIndex)
    } else if !global_schema {
        Err(IndexPartitionDiagnostic::NonGlobalSchema)
    } else {
        Ok(())
    }
}

pub(crate) struct IndexPartitionFacts {
    pub has_subpartitions: bool,
    pub supported_storage: bool,
    pub partitioned: bool,
    pub partition_keys: usize,
    pub subpartition_keys: usize,
    pub range_partition: bool,
    pub range_subpartition: bool,
}

pub(crate) struct IndexPartitionColumn {
    pub id: u64,
    pub position: i64,
    pub generated: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum IndexPartitionError<E> {
    Read(E),
    Diagnostic(IndexPartitionDiagnostic),
}

pub(crate) fn validate_index_partition_coverage<E>(
    facts: IndexPartitionFacts,
    mut read_key: impl FnMut(Level, usize) -> Result<IndexPartitionColumn, E>,
    mut has_generated_dependency: impl FnMut(u64) -> Result<bool, E>,
) -> Result<(), IndexPartitionError<E>> {
    use IndexPartitionDiagnostic::*;
    use IndexPartitionError::{Diagnostic, Read};

    if facts.has_subpartitions {
        return Err(Diagnostic(Subpartitions));
    }
    if !facts.supported_storage {
        return Err(Diagnostic(InvalidStorage));
    }
    if !facts.partitioned {
        return Ok(());
    }
    for (level, count, range) in [
        (Level::Partition, facts.partition_keys, facts.range_partition),
        (Level::Subpartition, facts.subpartition_keys, facts.range_subpartition),
    ] {
        for slot in 0..count {
            let column = read_key(level, slot).map_err(Read)?;
            if column.position > 0 {
                if range && column.position as usize != slot + 1 {
                    return Err(Diagnostic(RangePrefix));
                }
            } else if !column.generated {
                return Err(Diagnostic(MissingIndexColumn));
            } else if range {
                return Err(Diagnostic(RangeGenerated));
            } else if has_generated_dependency(column.id).map_err(Read)? {
                // A nonconstant generated partition key must itself be indexed.
                return Err(Diagnostic(MissingIndexColumn));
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
    fn range_index_coverage_requires_partition_order() {
        let facts = IndexPartitionFacts {
            has_subpartitions: false, supported_storage: true, partitioned: true,
            partition_keys: 1, subpartition_keys: 0, range_partition: true, range_subpartition: false,
        };
        let result = validate_index_partition_coverage::<()>(
            facts,
            |_, _| Ok(IndexPartitionColumn { id: 1, position: 2, generated: false }),
            |_| panic!("an indexed partition column does not need dependency lookup"),
        );
        assert_eq!(result, Err(IndexPartitionError::Diagnostic(IndexPartitionDiagnostic::RangePrefix)));
    }

    #[test]
    fn subpartition_diagnostic_precedes_storage_and_key_reads() {
        let facts = IndexPartitionFacts {
            has_subpartitions: true, supported_storage: false, partitioned: true,
            partition_keys: 1, subpartition_keys: 1, range_partition: false, range_subpartition: false,
        };
        let result = validate_index_partition_coverage::<()>(
            facts, |_, _| panic!("subpartitioned indexes are rejected before key reads"),
            |_| unreachable!(),
        );
        assert_eq!(result, Err(IndexPartitionError::Diagnostic(IndexPartitionDiagnostic::Subpartitions)));
    }

    #[test]
    fn generated_hash_key_keeps_dependency_reads_and_coverage_errors_distinct() {
        let check = |dependency| {
            validate_index_partition_coverage(
                IndexPartitionFacts {
                    has_subpartitions: false, supported_storage: true, partitioned: true,
                    partition_keys: 1, subpartition_keys: 0, range_partition: false, range_subpartition: false,
                },
                |_, _| Ok(IndexPartitionColumn { id: 1, position: 0, generated: true }),
                |_| dependency,
            )
        };
        assert_eq!(check(Ok(false)), Ok(()));
        assert_eq!(check(Ok(true)), Err(IndexPartitionError::Diagnostic(IndexPartitionDiagnostic::MissingIndexColumn)));
        assert_eq!(check(Err(-1)), Err(IndexPartitionError::Read(-1)));
    }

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
