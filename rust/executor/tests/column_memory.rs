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

use column_batch::{BatchError, ColumnWriter, VectorCache};
use executor::operator::{MemoryBudget, MemoryLimit};
use sql_types::Oid;
use std::sync::Arc;
use values::ScalarValue;

#[test]
fn a_cross_thread_reader_keeps_its_charge_until_the_last_slice_drops() {
    let budget = Arc::new(MemoryBudget::new(4096, None));
    let cache = VectorCache::with_account(1024, budget.clone());
    let declaration = Oid::BYTEA.sql_type();
    let mut writer = ColumnWriter::new(&declaration, 2, &cache).unwrap();
    let value = ScalarValue::binary(vec![0xff; 512].into());
    writer.append(&value).unwrap();
    writer.append(&ScalarValue::NULL).unwrap();
    let column = writer.seal().unwrap();
    let first = column.slice(0, 1);
    drop(column);
    cache.close();
    let mut other = budget.reserve();
    let active = cache.stats().active_bytes;
    assert!(active >= 512);
    other.grow(4096 - active).unwrap();
    assert_eq!(other.grow(1), Err(MemoryLimit));
    assert!(matches!(cache.borrow(1), Err(BatchError::Closed)));
    std::thread::spawn(move || {
        assert_eq!(
            first.read(&declaration, 0).unwrap().as_bytes().unwrap(),
            value.as_bytes().unwrap()
        );
    })
    .join()
    .unwrap();
    assert_eq!(cache.stats().active_bytes, 0);
    assert_eq!(cache.idle_bytes(), 0);
    other.grow(active).unwrap();
}

#[test]
fn idle_reuse_pressure_and_failure_do_not_overwrite_or_double_charge_the_input() {
    let budget = Arc::new(MemoryBudget::new(2048, None));
    let cache = VectorCache::with_account(2048, budget.clone());
    let mut first = cache.borrow(256).unwrap();
    first.extend(&[7; 256]).unwrap();
    let sealed = first.seal();
    assert_eq!(sealed.as_ptr().align_offset(64), 0);
    let slice = sealed.slice_with_length(2, 4);
    drop(sealed);
    assert_eq!(cache.idle_bytes(), 0);
    let mut next = cache.borrow(256).unwrap();
    next.extend(&[11; 256]).unwrap();
    assert_eq!(&slice[..], &[7; 4]);
    std::thread::spawn(move || drop(slice)).join().unwrap();
    let charged = cache.idle_bytes() + cache.stats().active_bytes;
    let mut reused = cache.borrow(256).unwrap();
    reused.resize(256).unwrap();
    assert_eq!(reused.as_ref(), &[0; 256]);
    assert_eq!(cache.stats().hits, 1);
    assert_eq!(cache.stats().active_bytes, charged);
    drop(reused);
    // Both old and new values are live during growth. Only the idle block
    // can be evicted to satisfy this request.
    next.resize(1600).unwrap();
    assert!(cache.stats().peak_active_bytes >= 1856);
    assert_eq!(next.resize(1900), Err(BatchError::MemoryLimit));
    assert_eq!(&next.as_ref()[..256], &[11; 256]);
    assert_eq!(next.len(), 1600);
    assert!(matches!(
        cache.borrow(usize::MAX),
        Err(BatchError::CapacityOverflow)
    ));
    assert_eq!(budget.reserve().grow(2048), Err(MemoryLimit));
    drop(next);
    assert_eq!(cache.stats().active_bytes, 0);
    assert!(cache.idle_bytes() >= 1600);
    budget.reserve().grow(2048).unwrap();
    assert_eq!(cache.idle_bytes(), 0);

    // The empty writer has nothing to protect while it gets a larger block.
    let cache = VectorCache::with_account(0, Arc::new(MemoryBudget::new(1087, None)));
    let mut initial = cache.borrow(1).unwrap();
    initial.extend(&[7; 1024]).unwrap();
    let published = initial.seal();
    assert_eq!(&published[..], &[7; 1024]);
    drop(published);
    assert_eq!(cache.stats().active_bytes, 0);
}

#[test]
fn failed_variable_length_column_releases_all_buffers_when_the_worker_exits() {
    let budget = Arc::new(MemoryBudget::new(1024, None));
    let declaration = Oid::TEXT.sql_type();
    let cache = VectorCache::with_account(0, budget.clone());
    let mut output = ColumnWriter::new(&declaration, 32, &cache).unwrap();
    output
        .append(&ScalarValue::binary(b"keep".as_slice().into()))
        .unwrap();
    assert_eq!(
        output.append(&ScalarValue::binary(vec![1; 1024].into())),
        Err(BatchError::MemoryLimit)
    );
    drop(output);
    assert_eq!(cache.stats().active_bytes, 0);
    assert_eq!(cache.idle_bytes(), 0);
    let mut output = ColumnWriter::new(&declaration, 1, &cache).unwrap();
    output
        .append(&ScalarValue::binary(b"ok".as_slice().into()))
        .unwrap();
    let published = output.seal().unwrap();
    drop(cache);
    assert_eq!(budget.reserve().grow(1024), Err(MemoryLimit));
    assert_eq!(
        published.read(&declaration, 0).unwrap().as_bytes().unwrap(),
        Some(b"ok".as_slice())
    );
    drop(published);
    budget.reserve().grow(1024).unwrap();
}

#[test]
fn a_wide_prefix_does_not_force_a_copy_for_every_short_string() {
    let budget = Arc::new(MemoryBudget::new(1024 * 1024, None));
    let cache = VectorCache::with_account(256 * 1024, budget.clone());
    let declaration = Oid::TEXT.sql_type();
    let mut writer = ColumnWriter::new(&declaration, 1024, &cache).unwrap();
    let wide = ScalarValue::binary(vec![b'w'; 192 * 1024].into());
    let short = ScalarValue::binary(vec![b's'; 128].into());
    for row in 0..1024 {
        writer.append(if row < 2 { &wide } else { &short }).unwrap();
    }
    let column = writer.seal().unwrap();
    assert_eq!(
        column.read(&declaration, 0).unwrap().as_bytes(),
        wide.as_bytes()
    );
    assert_eq!(
        column.read(&declaration, 1023).unwrap().as_bytes(),
        short.as_bytes()
    );
    assert!(cache.stats().allocations < 12, "{:?}", cache.stats());
    drop(column);
    cache.close();
    budget.reserve().grow(1024 * 1024).unwrap();
}

#[test]
fn an_idle_value_block_cannot_starve_a_later_offset_or_value_buffer() {
    for idle_limit in [0, 6000] {
        let budget = Arc::new(MemoryBudget::new(6000, None));
        let cache = VectorCache::with_account(idle_limit, budget.clone());
        let text = Oid::TEXT.sql_type();
        for (rows, size) in [(32, 3500), (256, 2000)] {
            let mut writer = ColumnWriter::new(&text, rows, &cache).unwrap();
            let value = ScalarValue::binary(vec![b'x'; size].into());
            writer.append(&value).unwrap();
            let column = writer.seal().unwrap();
            assert_eq!(column.read(&text, 0).unwrap().as_bytes(), value.as_bytes());
            assert!(column.read(&text, rows - 1).unwrap().is_null());
        }
        cache.close();
        budget.reserve().grow(6000).unwrap();
    }
}

#[test]
fn record_descriptors_and_payloads_share_the_column_reservation() {
    let budget = Arc::new(MemoryBudget::new(2048, None));
    let cache = VectorCache::with_account(0, budget.clone());
    let declaration = Oid::RECORD_ARRAY.sql_type();
    for (fields, payload) in [(1024, 2), (1, 4096)] {
        let value = ScalarValue::record_array(
            vec![b'x'; payload].into(),
            vec![Oid::INT4.sql_type(); fields],
        );
        let mut output = ColumnWriter::new(&declaration, 1, &cache).unwrap();
        assert_eq!(output.append(&value), Err(BatchError::MemoryLimit));
        drop(output);
        budget.reserve().grow(2048).unwrap();
    }
}

#[test]
fn growth_can_recover_spare_bytes_held_by_the_unpublished_prefix() {
    let text = Oid::TEXT.sql_type();
    for idle_limit in [0, 3250] {
        let budget = Arc::new(MemoryBudget::new(3250, None));
        let cache = VectorCache::with_account(idle_limit, budget.clone());
        let mut writer = ColumnWriter::new(&text, 3, &cache).unwrap();
        let sizes = [1024, 100, 600];
        for (index, size) in sizes.iter().enumerate() {
            writer
                .append(&ScalarValue::binary(vec![b'a' + index as u8; *size].into()))
                .unwrap();
        }
        let column = writer.seal().unwrap();
        for (index, size) in sizes.iter().enumerate() {
            assert_eq!(
                column
                    .read(&text, index)
                    .unwrap()
                    .as_bytes()
                    .unwrap()
                    .unwrap(),
                vec![b'a' + index as u8; *size]
            );
        }
        drop(column);
        cache.close();
        budget.reserve().grow(3250).unwrap();
    }
}

#[test]
fn partial_numeric_writes_cannot_be_reused_or_published() {
    let budget = Arc::new(MemoryBudget::new(2048, None));
    let cache = VectorCache::with_account(0, budget.clone());
    let numeric = Oid::NUMERIC.sql_type();
    let decimal = |digits: &[u8]| {
        ScalarValue::decimal_with_type(&numeric, values::Decimal::from_sql_text(digits).unwrap())
            .unwrap()
    };
    let mut writer = ColumnWriter::new(&numeric, 1, &cache).unwrap();
    assert_eq!(
        writer.append(&decimal(&vec![b'9'; 10000])),
        Err(BatchError::MemoryLimit)
    );
    assert_eq!(writer.append(&decimal(b"7")), Err(BatchError::MemoryLimit));
    assert!(matches!(
        writer.seal_written(),
        Err(BatchError::MemoryLimit)
    ));
    budget.reserve().grow(2048).unwrap();
}

#[test]
fn sealed_variable_columns_release_excess_without_penalizing_a_large_final_field() {
    for (limit, lengths) in [
        (11000, vec![[1024, 0, 128], [3000, 100, 1], [3500, 0, 0]]),
        (3500, vec![[1000, 800, 0], [1100, 0, 0]]),
        (9500, vec![[3000, 500, 2400]]),
        (11200, vec![[3000, 500, 1300], [5500, 0, 0]]),
        (9000, vec![[3000, 500, 1], [3600, 0, 0]]),
        (9500, vec![[3000, 500, 1], [3600, 0, 0]]),
    ] {
        let budget = Arc::new(MemoryBudget::new(limit, None));
        let cache = VectorCache::with_account(0, budget.clone());
        let text = Oid::TEXT.sql_type();
        let columns: Vec<_> = lengths
            .iter()
            .map(|sizes| {
                let mut writer = ColumnWriter::new(&text, 3, &cache).unwrap();
                for &size in sizes {
                    writer
                        .append(&ScalarValue::binary(vec![b'x'; size].into()))
                        .unwrap();
                }
                writer.seal().unwrap()
            })
            .collect();
        for (column, sizes) in columns.iter().zip(lengths) {
            for (position, size) in sizes.into_iter().enumerate() {
                let value = column.read(&text, position).unwrap();
                assert_eq!(value.as_bytes().unwrap().unwrap(), vec![b'x'; size]);
            }
        }
        drop(columns);
        budget.reserve().grow(limit).unwrap();
    }
}

#[test]
fn unused_capacity_is_available_to_other_writers_and_operator_state() {
    let text = Oid::TEXT.sql_type();
    for limit in [9900, 14200] {
        let budget = Arc::new(MemoryBudget::new(limit, None));
        let cache = VectorCache::with_account(column_batch::DEFAULT_IDLE_BYTES, budget.clone());
        let data = if limit == 9900 {
            vec![[3000, 0], [500, 0], [1, 3600]]
        } else {
            vec![[3000, 0], [500, 0], [0, 0], [1000, 0]]
        };
        let mut columns = [0, 1].map(|_| ColumnWriter::new(&text, data.len(), &cache).unwrap());
        for (index, sizes) in data.iter().enumerate() {
            for (writer, &size) in columns.iter_mut().zip(sizes) {
                writer
                    .append(&ScalarValue::binary(vec![index as u8; size].into()))
                    .unwrap();
            }
        }
        let values = columns.map(|writer| writer.seal().unwrap());
        if limit == 14200 {
            budget.reserve().grow(1000).unwrap();
        }
        for (index, sizes) in data.into_iter().enumerate() {
            for (column, size) in values.iter().zip(sizes) {
                assert_eq!(
                    column
                        .read(&text, index)
                        .unwrap()
                        .as_bytes()
                        .unwrap()
                        .unwrap(),
                    vec![index as u8; size]
                );
            }
        }
        drop(values);
        assert_eq!(cache.stats().active_bytes, 0);
        cache.clear_idle();
        budget.reserve().grow(limit).unwrap();
    }
    let budget = Arc::new(MemoryBudget::new(5300, None));
    let cache = VectorCache::with_account(4096, budget.clone());
    for size in [2000, 1500] {
        drop(cache.borrow(size).unwrap());
    }
    let mut first = ColumnWriter::new(&text, 3, &cache).unwrap();
    let write = |writer: &mut ColumnWriter<'_>, size| {
        writer
            .append(&ScalarValue::binary(vec![b'x'; size].into()))
            .unwrap();
    };
    write(&mut first, 1000);
    write(&mut first, 500);
    let mut second = ColumnWriter::new(&text, 3, &cache).unwrap();
    for size in [1000, 500, 0] {
        write(&mut second, size);
    }
    let held = second.seal().unwrap();
    write(&mut first, 500);
    let result = first.seal().unwrap();
    for (column, length) in [(result, 500), (held, 0)] {
        assert_eq!(
            column
                .read(&text, 2)
                .unwrap()
                .as_bytes()
                .unwrap()
                .unwrap()
                .len(),
            length
        );
    }
    budget.reserve().grow(5300).unwrap();
}

#[test]
fn repeated_variable_results_reuse_both_working_and_sealed_blocks() {
    for (limit, sizes) in [
        (30000, [3000, 500, 1]),
        (256 * 1024, [80 * 1024, 70 * 1024, 0]),
        (256 * 1024, [80 * 1024, 60 * 1024, 0]),
    ] {
        let budget = Arc::new(MemoryBudget::new(limit, None));
        let cache = VectorCache::with_account(column_batch::DEFAULT_IDLE_BYTES, budget.clone());
        let text = Oid::TEXT.sql_type();
        let batch = || {
            let mut writer = ColumnWriter::new(&text, 3, &cache).unwrap();
            for size in sizes {
                writer
                    .append(&ScalarValue::binary(vec![b'x'; size].into()))
                    .unwrap();
            }
            let result = writer.seal().unwrap();
            assert_eq!(
                result.read(&text, 2).unwrap().as_bytes().unwrap().unwrap(),
                vec![b'x'; sizes[2]]
            );
        };
        batch();
        batch();
        let warm = cache.stats().allocations;
        for _ in 0..30 {
            batch();
            assert_eq!(cache.stats().allocations, warm);
            budget.reserve().grow(15000).unwrap();
        }
        // A join or sort reservation can reclaim idle buffers on the same
        // account, including ones held by another participant's reply cache.
        let second = VectorCache::with_account(4096, budget.clone());
        drop(second.borrow(1024).unwrap());
        assert!(cache.idle_bytes() > 0 && second.idle_bytes() > 0);
        budget.reserve().grow(limit).unwrap();
        assert_eq!((cache.idle_bytes(), second.idle_bytes()), (0, 0));
    }
    // A smaller idle result from a previous shape must not prevent
    // acquiring the working capacity that a cold cache would provide.
    for (limit, batches) in [
        (3500, [[1000, 500, 0], [1000, 400, 500]]),
        (3200, [[1500, 0, 0], [1000, 500, 200]]),
        (3400, [[1500, 0, 0], [1000, 500, 500]]),
    ] {
        let budget = Arc::new(MemoryBudget::new(limit, None));
        let cache = VectorCache::with_account(column_batch::DEFAULT_IDLE_BYTES, budget.clone());
        let sibling = VectorCache::with_account(4096, budget);
        drop(sibling.borrow(100).unwrap());
        let text = Oid::TEXT.sql_type();
        for sizes in batches {
            let mut writer = ColumnWriter::new(&text, sizes.len(), &cache).unwrap();
            for size in sizes {
                writer
                    .append(&ScalarValue::binary(vec![b'x'; size].into()))
                    .unwrap();
            }
            let result = writer.seal().unwrap();
            assert_eq!(
                result
                    .read(&text, 2)
                    .unwrap()
                    .as_bytes()
                    .unwrap()
                    .unwrap()
                    .len(),
                sizes[2]
            );
        }
    }
}

#[test]
fn speculative_growth_leaves_room_for_the_next_column_with_or_without_idle_blocks() {
    for (limit, first, next) in [(3670, 1024, [200, 1300]), (3600, 1000, [500, 1200])] {
        for idle_limit in [0, 4096] {
            let budget = Arc::new(MemoryBudget::new(limit, None));
            let sibling = VectorCache::with_account(idle_limit, budget.clone());
            drop(sibling.borrow(1).unwrap());
            let cache = VectorCache::with_account(idle_limit, budget);
            let declaration = Oid::TEXT.sql_type();
            let mut columns = [0, 1].map(|_| ColumnWriter::new(&declaration, 3, &cache).unwrap());
            for lengths in [[first, 0], next, [0, 0]] {
                for (column, size) in columns.iter_mut().zip(lengths) {
                    column
                        .append(&ScalarValue::binary(vec![b'x'; size].into()))
                        .unwrap();
                }
            }
            for (column, size) in columns.into_iter().zip(next) {
                let value = column.seal().unwrap().read(&declaration, 1).unwrap();
                assert_eq!(value.as_bytes().unwrap().unwrap().len(), size);
            }
        }
    }
}

#[test]
fn an_idle_sibling_cannot_prevent_space_for_the_next_equal_value() {
    let declaration = Oid::TEXT.sql_type();
    for idle_limit in [0, 4096] {
        let budget = Arc::new(MemoryBudget::new(3400, None));
        let sibling = VectorCache::with_account(idle_limit, budget.clone());
        drop(sibling.borrow(1).unwrap());
        let cache = VectorCache::with_account(idle_limit, budget);
        let mut column = ColumnWriter::new(&declaration, 3, &cache).unwrap();
        let sizes = [1000, 500, 500];
        for size in sizes {
            column
                .append(&ScalarValue::binary(vec![b'x'; size].into()))
                .unwrap();
        }
        let values = column.seal().unwrap();
        for (row, size) in sizes.into_iter().enumerate() {
            let value = values.read(&declaration, row).unwrap();
            assert_eq!(value.as_bytes().unwrap().unwrap(), vec![b'x'; size]);
        }
    }
}

#[test]
fn a_private_prefix_keeps_or_releases_spare_space_on_demand() {
    let declaration = Oid::TEXT.sql_type();
    for (limit, sibling_bytes, lengths) in [
        (3600, 1, [[1000, 0], [500, 0], [500, 0]]),
        (3600, 1, [[1000, 0], [500, 1200], [0, 0]]),
        (3600, 1, [[1000, 0], [500, 1200], [200, 0]]),
        (3600, 1, [[1000, 0], [500, 0], [200, 1200]]),
        (4300, 1, [[1000, 0], [500, 900], [500, 0]]),
        (4100, 1100, [[1000, 0], [100, 2060], [0, 0]]),
    ] {
        for warmup in [None, Some(0), Some(2000)] {
            let budget = Arc::new(MemoryBudget::new(limit, None));
            let sibling = VectorCache::with_account(4096, budget.clone());
            let cache = VectorCache::with_account(if warmup.is_some() { 4096 } else { 0 }, budget);
            if let Some(bytes) = warmup {
                drop(cache.borrow(bytes).unwrap());
            } else {
                drop(sibling.borrow(sibling_bytes).unwrap());
            }
            let mut columns = [0, 1].map(|_| ColumnWriter::new(&declaration, 3, &cache).unwrap());
            for (row, sizes) in lengths.iter().enumerate() {
                for (writer, &size) in columns.iter_mut().zip(sizes) {
                    writer
                        .append(&ScalarValue::binary(vec![row as u8; size].into()))
                        .unwrap();
                }
            }
            for (slot, writer) in columns.into_iter().enumerate() {
                let values = writer.seal().unwrap();
                for (row, sizes) in lengths.iter().enumerate() {
                    let value = values.read(&declaration, row).unwrap();
                    assert_eq!(
                        value.as_bytes().unwrap().unwrap(),
                        vec![row as u8; sizes[slot]]
                    );
                }
            }
        }
    }
}

#[test]
fn sealing_releases_the_rest_of_a_partially_trimmed_prefix() {
    let declaration = Oid::TEXT.sql_type();
    for idle in [0, 4096] {
        let budget = Arc::new(MemoryBudget::new(3600, None));
        let cache = VectorCache::with_account(idle, budget);
        let mut columns = [0, 1].map(|_| ColumnWriter::new(&declaration, 3, &cache).unwrap());
        for lengths in [[1000, 0], [700, 1100], [0, 0]] {
            for (writer, size) in columns.iter_mut().zip(lengths) {
                writer
                    .append(&ScalarValue::binary(vec![b'x'; size].into()))
                    .unwrap();
            }
        }
        let values = columns.map(|column| column.seal().unwrap());
        let _next = ColumnWriter::new(&declaration, 3, &cache).unwrap();
        for (column, size) in values.iter().zip([700, 1100]) {
            let row = column.read(&declaration, 1).unwrap();
            assert_eq!(row.as_bytes().unwrap().unwrap().len(), size);
        }
    }
}

#[test]
fn a_short_lived_reservation_does_not_strand_the_next_growth_increment() {
    for (limit, temporary, hold, sizes) in [
        (5500, 3300, false, vec![1000, 700, 400, 1300]),
        (7450, 1900, true, vec![1000, 700, 400, 1200, 800]),
        (5600, 0, false, vec![1000, 700, 700, 800, 0]),
    ] {
        let budget = Arc::new(MemoryBudget::new(limit, None));
        let cache = VectorCache::with_account(0, budget.clone());
        let declaration = Oid::TEXT.sql_type();
        let mut column = ColumnWriter::new(&declaration, sizes.len(), &cache).unwrap();
        for (row, &size) in sizes.iter().enumerate() {
            let mut other = budget.reserve();
            if row == 2 {
                other.grow(temporary).unwrap();
                if !hold {
                    drop(other);
                }
            }
            column
                .append(&ScalarValue::binary(vec![row as u8; size].into()))
                .unwrap();
        }
        let values = column.seal().unwrap();
        for (row, &size) in sizes.iter().enumerate() {
            let value = values.read(&declaration, row).unwrap();
            assert_eq!(value.as_bytes().unwrap().unwrap(), vec![row as u8; size]);
        }
    }
    let text = Oid::TEXT.sql_type();
    for (limit, lengths, prewarm) in [
        (
            7600,
            vec![[500, 2000], [400, 300], [0, 300], [0, 1000]],
            2300,
        ),
        (8000, vec![[1000, 2000], [100, 500], [0, 1500]], 0),
        (
            48005,
            vec![[8250, 6400], [6750, 5600], [0, 4000], [1500, 0], [0, 0]],
            0,
        ),
        (7300, vec![[1000, 2000], [200, 400], [0, 800]], 0),
        (10000, vec![[2000, 2500], [1000, 300], [1000, 0]], 0),
        (
            8682,
            vec![[1401, 2000], [200, 400], [0, 700], [0, 500]],
            1999,
        ),
        (10500, vec![[2500, 2000], [500, 500], [2000, 0], [0, 0]], 0),
    ] {
        for idle in [0, 4096] {
            let budget = Arc::new(MemoryBudget::new(limit, None));
            let cache = VectorCache::with_account(idle, budget);
            if prewarm != 0 {
                drop(cache.borrow(prewarm).unwrap());
            }
            let mut writers =
                [0, 1].map(|_| ColumnWriter::new(&text, lengths.len(), &cache).unwrap());
            for sizes in &lengths {
                for (writer, &size) in writers.iter_mut().zip(sizes) {
                    writer
                        .append(&ScalarValue::binary(vec![b'v'; size].into()))
                        .unwrap_or_else(|error| {
                            panic!("limit={limit} idle={idle} row={sizes:?}: {error:?}")
                        });
                }
            }
            let results = writers.map(|writer| writer.seal().unwrap());
            for (row, sizes) in lengths.iter().enumerate() {
                for (column, size) in results.iter().zip(sizes) {
                    assert_eq!(
                        column
                            .read(&text, row)
                            .unwrap()
                            .as_bytes()
                            .unwrap()
                            .unwrap()
                            .len(),
                        *size
                    );
                }
            }
        }
    }
}

#[test]
fn retained_short_batches_release_unused_fixed_capacity() {
    use column_batch::{DataChunk, RowCollector, RowSet};
    use sql_types::{ColumnDesc, RowLayout};
    let cache = VectorCache::with_account(0, Arc::new(MemoryBudget::new(1024 * 1024, None)));
    let integer = Oid::INT8.sql_type();
    let layout = RowLayout::new(vec![ColumnDesc::new(integer.clone(), true); 64]);
    let mut retained = Vec::new();
    for group in 0..4 {
        let mut input = DataChunk::default();
        let mut values = (0..32)
            .map(|i| {
                let mut writer = ColumnWriter::new(&integer, 1, &cache).unwrap();
                writer.append(&ScalarValue::bigint(group * 32 + i)).unwrap();
                writer.seal().unwrap()
            })
            .collect::<Vec<_>>();
        values.extend_from_within(..);
        input.replace(&layout, 1, values, RowSet::All).unwrap();
        let collector = RowCollector::new(&layout, &cache, 1024);
        let (collector, _) = collector.append(&input).unwrap();
        let mut output = DataChunk::default();
        collector.finish(&mut output).unwrap();
        retained.push(output);
    }
    assert!(cache.stats().active_bytes < 16 * 1024);
    for (group, chunk) in retained.iter().enumerate() {
        let mut row = Vec::new();
        chunk.row(&layout, 0, &mut row).unwrap();
        assert_eq!(row[63], ScalarValue::bigint((group * 32 + 31) as i64));
    }
}

#[test]
fn a_single_wide_value_moves_to_arrow_with_its_storage_metadata_and_charge() {
    const LIMIT: usize = 512 * 1024;
    let budget = Arc::new(MemoryBudget::new(LIMIT, None));
    let cache = VectorCache::with_account(0, budget.clone());
    let declaration = Oid::TEXT.sql_type();
    let payload: Arc<[u8]> = vec![b'x'; 384 * 1024].into();
    let owner = Arc::downgrade(&payload);
    let value = ScalarValue::stored_bytes(&declaration, payload, 128, true).unwrap();
    let column = ColumnWriter::singleton(&declaration, &value, &cache).unwrap();
    drop(value);
    cache.close();
    assert!(owner.upgrade().is_some());
    assert!(budget.reserve().grow(LIMIT / 2).is_err());
    let restored = column.read(&declaration, 0).unwrap();
    assert_eq!(restored.stored_size(), Some(128));
    assert!(restored.is_pglz());
    assert_eq!(restored.as_bytes().unwrap().unwrap().len(), 384 * 1024);
    drop(restored);
    drop(column);
    assert!(owner.upgrade().is_none());
    budget.reserve().grow(LIMIT).unwrap();
}
