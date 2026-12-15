# Values and data chunks

For the declaration API and migration table see [SQL declarations](../types/README.md).

Use a [`ScalarValue`](src/scalar_value.rs) for a value that must outlive its
source. It preserves its SQL declaration, including the type of a null,
integer width, decimal precision and scale, text collation or ordered labels.
For example, `ScalarValue::integer(7)` and `ScalarValue::bigint(7)` have different
declarations and share the same physical width. Use SQL comparison and
assignment rules when coercion is required.

A [`Vector`](src/data_chunk.rs) holds one declaration and a logical sequence of
values. A `DataChunk` groups equally long vectors by position. Output names
belong to the result descriptor. A chunk can have rows even with zero columns.

## Write and read a chunk

```rust
use values::{DataChunkWriter, Error, ScalarValue, Vector};
use types::LogicalType;

fn main() -> Result<(), Error> {
    let declarations = [LogicalType::I64, LogicalType::I64];
    let mut out = DataChunkWriter::with_types(3, declarations.iter().map(Some));
    let totals = out.column(0)?;
    totals.set_i64(0, 20)?;
    totals.set_null(1)?;
    totals.set_i64(2, 60)?;
    out.attach(1, Vector::constant(ScalarValue::bigint(100), 3))?;

    let chunk = out.finish()?.select(vec![2, 0, 2, 1])?;
    assert_eq!(chunk.column(0)?.read_i64(0)?, Some(60));
    assert_eq!(chunk.column(0)?.read_i64(3)?, None);
    let kept = chunk.row(1)?.to_owned_row()?;
    drop(chunk);
    assert_eq!(kept.values()[0].as_i64()?, Some(20));
    Ok(())
}
```

Choose one way to populate each [output slot](src/data_chunk/writer.rs).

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
| Process a row before releasing the chunk | `DataChunk::row` returns a `RowView`. Call `value(column_index)` on it. |
| Keep a row | `RowView::to_owned_row` makes a `Row`. `RowAccess` is the common reader trait. |
| Read a numeric column | `i64_view` and the other typed views expose dense, indexed or constant input when available. |
| Exchange Arrow data | [`DataChunk::from_arrow` and `to_arrow`](src/data_chunk/arrow.rs) convert between a `DataChunk` and an Arrow `RecordBatch` using a checked schema. |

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
`Batch` with `DataChunk` and `BatchWriter` with `DataChunkWriter`.

Call `QueryBatches::next_chunk(max_rows)` to pull an immutable `DataChunk`.
`next_batch` materializes owned rows. [The SQL session](../sql/src/session.rs)
passes result descriptors and a chunk to the callback. It sends a final
zero-row chunk carrying the output declarations, even for an empty result.
[The PostgreSQL encoder](../server/src/postgres/output.rs) reads borrowed
rows and encodes each field for the wire.

See the [buffer and type tests](src/data_chunk/tests.rs), [batch expression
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
only Decimal, DecimalError and the decimal module.

## Column layout and SQL semantics

A vector stores its declaration, row count and one of three private layouts.

| Layout | What a reader sees | What selection does |
| --- | --- | --- |
| Flat | One Arrow array | A contiguous slice shares the buffers and retains the validity offset. |
| Constant | One scalar, including a typed NULL | Only the logical row count changes. |
| Selected | An array and a window into physical row indices | A slice advances the window. Reordering composes indices once, including duplicates. |

Use `i64_view()` for signed integer operations. A TIME, a timestamp and a
DECIMAL(18,2) coefficient also occupy eight bytes. Their declarations exclude
them from integer arithmetic. Use `decimal_view()` for borrowed coefficients.
The direct output slices require the exact unrestricted numeric declaration.
Use `set_view` for constrained values. A failed append leaves the written
prefix available through `finish_rows`.

DECIMAL uses 32, 64, 128 and 256 bits for precision 1–9, 10–18, 19–38 and
39–65 respectively. A writer checks the coefficient and exact scale before
appending. Convert explicitly to change the scale. For instance, 3.50 has
coefficient 350 at scale 2. SQL compares it equal to 3.5 while Rust structural
equality preserves the scale. SQL text and PG NUMERIC retain both fractional
digits.

## Text values and comparisons

Read the rule from the vector declaration or a `ScalarValueView::Text`.
The internal Arrow BinaryArray stores bytes for both text and binary
strings. For the UTF-8 bytes of 好, SQL SUBSTRING at position 2 with length
1 produces empty text for VARCHAR and byte A5 for VARBINARY.

Supply a declaration to `ScalarValue::from_bytes`, `ScalarValue::bytes`
or `ScalarValueView::try_bytes`. They validate the encoding and width before
accepting a value. The vector writer applies the same checks before appending.
Slices, projections and repeated selections retain the validated buffers.
A successful prefix scan only validates the characters it consumed.

| Previous API | Migration |
| --- | --- |
| ScalarValue::text and with_text_type | Handle the Result. Use the former to validate bytes without a declared length. The latter requires compatible encodings. |
| utf8_character_widths and decode_utf8 | Use rule.charset() and its char_widths, char_count, char_range, prefix_by_chars or prefix_by_bytes methods. InvalidInput carries the byte offset valid_up_to. |
| fixed_char_key | Use compare_text with the bound rule. Only two fixed CHAR operands trim U+0020. Use the same Padding for compare_with_padding and hash_into. |
| ToUtf8Text and ConvertUtf8 | Use ToText for a checked conversion and ConvertCharset for explicit SQL CONVERT. The latter returns NULL on invalid input and reports InvalidEncoding with the character set and borrowed suffix. |

At the Arrow boundary, CHAR and VARCHAR require SQL type, character limit,
character set and canonical collation metadata. Utf8 imports accept the
utf8mb4 spelling and its utf8 and utf8mb3 aliases. Binary fields reject
text metadata. TEXT exchange remains unsupported. The PostgreSQL adapter
uses UTF-8 for text, rejects embedded NUL and preserves every BYTEA byte.

## Time and interchange

Use checked [temporal constructors](src/temporal.rs) for finite values.
Dates count days from 2000-01-01. Local datetimes and UTC instants count
microseconds from that epoch. TIME counts microseconds since midnight and
includes 24:00:00. Use `Temporal::infinity(id, negative)` for explicit
infinities. Invalid calendar fields produce SQLSTATE `22008` and malformed
input produces `22007`. Timestamp precision rounds signed microseconds about
the PG epoch, with half units rounded away from zero.

| SQL type | Internal Arrow array | [Exchange format](src/data_chunk/arrow.rs) |
| --- | --- | --- |
| DATE | Int32 | Date32, adding 10,957 days on export |
| DATETIME(p) | Int64 | Timestamp in microseconds without a time zone |
| TIMESTAMP(p) | Int64 | Timestamp in microseconds with the UTC time zone |
| TIME(p) | Int64 | Time64 in microseconds |
| DECIMAL(p,s) | Decimal32, Decimal64, Decimal128 or Decimal256 | Same coefficient width, precision and scale |

Both timestamp formats add 946,684,800,000,000 microseconds on export.
Import subtracts the same offset. The field key
`seekdb.sql.fractional_seconds` records precision 0 through 6. A microsecond
field without this key uses 6. Export rejects visible infinities, 24:00:00
and Unix microsecond overflow. NULL and filtered rows skip conversion.

Flat compatible numbers and binary data share buffers. UTF-8 conversion
validates strings and shares their byte storage. TIME reuses the payload after
checking the endpoint. Reordering, expanding constants, integer width changes
and epoch conversion materialize data. The caller supplies field names,
nullability and SQL metadata. Direct PG date and time result codecs remain
unsupported.

## Rust API changes for time and decimal values

| Previous API | Migration |
| --- | --- |
| CalendarDate, CalendarDateTime, DateRepresentation and optional epoch offsets | Parse with `Temporal::parse_canonical_literal` or use `date`, `datetime`, `timestamp`, `time` and `year`. Use `ScalarValue::null` for SQL NULL. Inspect `id()` and `encoded()`. |
| FractionalSecondsMode, assignment zero-date flags | Use `Temporal::assign(target, precision, inputs)`. Handle `Ok(None)` as a typed NULL when converting an infinite timestamp to TIME. |
| EvalContext and TemporalInputs statement_timestamp | Pass Unix microseconds in `statement_unix_micros`. Zone callbacks receive Unix seconds. |
| TemporalLiteralValue and the zero-date literal variant | Return `binding::TemporalValue { value, scale }` from the converter. The bound literal stores a checked PG payload and its declaration. |
| PhysicalExprKind::CastDateTime | Use `PhysicalExprKind::AssignTemporal` with the target declaration. |
| DecimalDisplay, with_display(), display() | Use `Decimal::scale()` and `to_sql_text()`. Keep presentation overrides in the formatter. |

Rebuild transient plans and chunks when upgrading. Only pass known PG
encodings to `from_pg_encoded`. Reject legacy zero-date sentinels and
unversioned external payloads. Explicitly convert recognized Unix values
before constructing a SQL value. This change introduces no new on-disk row
encoding.
