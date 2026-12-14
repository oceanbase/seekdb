# Values and columnar batches

For the declaration API and migration table see [SQL declarations](../types/README.md).

Use a [`ScalarValue`](src/scalar_value.rs) for a value that must outlive its
source. It preserves its SQL declaration, including the type of a null,
integer width, decimal precision and scale, text collation or ordered labels.
For example, `ScalarValue::integer(7)` and `ScalarValue::bigint(7)` have different
declarations and share the same physical width. Use SQL comparison and
assignment rules when coercion is required.

A [`Vector`](src/batch.rs) holds one declaration and a logical sequence of
values. A `ColumnarBatch` groups equally long vectors by position. Output names
belong to the result descriptor. A batch can have rows even with zero columns.

## Write and read a batch

```rust
use values::{ColumnarBatchWriter, Error, ScalarValue, Vector};
use types::LogicalType;

fn main() -> Result<(), Error> {
    let declarations = [LogicalType::I64, LogicalType::I64];
    let mut out = ColumnarBatchWriter::with_types(3, declarations.iter().map(Some));
    let totals = out.column(0)?;
    totals.set_i64(0, 20)?;
    totals.set_null(1)?;
    totals.set_i64(2, 60)?;
    out.attach(1, Vector::constant(ScalarValue::bigint(100), 3))?;

    let batch = out.finish()?.select(vec![2, 0, 2, 1])?;
    assert_eq!(batch.column(0)?.read_i64(0)?, Some(60));
    assert_eq!(batch.column(0)?.read_i64(3)?, None);
    let kept = batch.row(1)?.to_owned_row()?;
    drop(batch);
    assert_eq!(kept.values()[0].as_i64()?, Some(20));
    Ok(())
}
```

Choose one way to populate each [output slot](src/batch/writer.rs).

- `forward(dst, &input, src)` shares a vector, including its selection.
- `attach(dst, vector)` installs a result of the declared type and length.
- `column(dst)?` gives exclusive access to a `VectorWriter`. Append values in
  logical order. Use `set_view` to consume a borrowed field before a cursor
  advances. Use `finish_rows(n)` for a short read at the end of a scan.

## Choose the least expensive access that meets the lifetime requirement

| Need | API |
| --- | --- |
| Inspect one value | `ScalarValue::view` or `Vector::get` returns a borrowed `ScalarValueView`. |
| Keep a value | `Vector::get_value` returns a `ScalarValue` with the column declaration. |
| Process a row before releasing the batch | `ColumnarBatch::row` returns a `RowView`. Call `value(column_index)` on it. |
| Keep a row | `RowView::to_owned_row` makes a `Row`. `RowAccess` is the common reader trait. |
| Read a numeric column | `i64_view` and the other typed views expose dense, indexed or constant input when available. |
| Exchange Arrow data | [`ColumnarBatch::from_arrow` and `to_arrow`](src/batch/arrow.rs) check the supported SQL and Arrow declarations. |

Each column resolves its own logical row index. For example, filtering can
leave the source IDs indexed, the computed totals dense and a marker constant.
A kernel must check visibility and validity before evaluating an operation
that can fail. Check the view of **each** input before choosing a contiguous
loop. A slice may start at a nonzero bit offset. Arrow export can reuse
compatible contiguous buffers. Gathering indices, expanding constants and
converting widths can allocate.

## Migrating callers

Replace `Value` and plan-local type handles with `ScalarValue`. Construct a
typed null with `ScalarValue::null(declaration)`. For bytes use
`ScalarValue::from_bytes(&declaration, bytes)` after SQL assignment has applied
padding or truncation. Replace `ValueRef` with `ScalarValueView`, `OwnedRow` with
`Row`, `ColumnReader` with `Vector`, `ColumnWriter` with `VectorWriter`,
`Batch` with `ColumnarBatch` and `BatchWriter` with `ColumnarBatchWriter`.

Pull `QueryBatches::next_columns` when the consumer accepts a batch.
`next_batch` materializes owned rows. [The SQL session](../sql/src/session.rs)
passes result descriptors and a batch to the callback. It sends a final
zero-row batch carrying the output declarations, even for an empty result.
[The PostgreSQL encoder](../server/src/postgres/output.rs) reads borrowed
rows and encodes each field for the wire.

See the [buffer and type tests](src/batch/tests.rs), [batch expression
evaluation](../scalar/src/batch.rs) and [session tests](../sql/src/session/tests.rs).

## Borrowing and retaining types

Use `Vector::logical_type()` or `VectorWriter::logical_type()` to borrow the
declaration. Use `type_id()` or `physical_type()` for dispatch. The former
`TypedValue::logical_type()` and `ScalarView::logical_type()` now correspond
to `ScalarValue::to_logical_type()` and `ScalarValueView::to_logical_type()`.
They produce independent declarations and may allocate for inline values.

Import `ColumnDesc` and `RowLayout` from `types`. Use
`values::arrow::schema(&layout, &names)` or
`values::arrow::schema_with_coercibility(&layout, &names, &ranks)`.
Enable the runtime feature for these APIs. Disabling default features leaves
only Decimal, DecimalDisplay, DecimalError and the decimal module.
