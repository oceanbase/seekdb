# SQL declarations in SeekRust

Use [LogicalTypeId](src/logical_type.rs) to dispatch on a SQL kind. A
[LogicalType](src/logical_type.rs) holds the complete, immutable declaration.
Built-ins reference static definitions. Cloning a parameterized declaration
shares its definition. Two independently constructed declarations compare
equal when their kinds and parameters agree.

```rust
use charset::TextCollation;
use types::{ColumnDesc, LogicalType, LogicalTypeId, PhysicalType};

let amount = LogicalType::decimal(18, 2).unwrap();
assert_eq!(amount.decimal_parts(), Some((18, 2)));
assert_eq!(amount.physical_type(), PhysicalType::I64);

let code = LogicalType::varchar(20, TextCollation::DEFAULT);
let slot = ColumnDesc::new(code, true);
assert_eq!(slot.logical_type.max_chars(), Some(20));
assert_eq!(slot.logical_type.id(), LogicalTypeId::Varchar);
```

The physical type selects a payload layout. For example, an I24 integer,
a DECIMAL(18,2) coefficient and a DATETIME value can all occupy I64 slots.
Choose the SQL operation, range and conversion policy from the declaration.
Use the field or catalog codec for external IDs.

## Text declarations

Use `LogicalType::text_collation()` to obtain a bound text rule and
`rule.charset()` to interpret its payload. For example, a VARCHAR(4)
with C ordering has a four-byte maximum per character and a sixteen-byte
payload limit. VARBINARY(4) has a one-byte unit and four bytes in total.
`max_bytes_per_unit()` returns `None` for non-string declarations.
`max_bytes()` also returns `None` if a character limit overflows.

CHAR and VARCHAR limits count Unicode scalar values under UTF-8. TEXT tiers
limit bytes and require a complete character at the truncation point.
BLOB tiers allow any bytes. The binder uses the same
[substring positions](src/substring.rs) as the evaluator. Explicit character
sets and collations must agree. Unqualified literals get the connection
rule at binding. A column inherits its table default unless explicitly
overridden.

## Migrating Rust callers

| Previous entry point | Current entry point |
| --- | --- |
| IntegerType, IntegerWidth, BIGINT | LogicalType::I64, LogicalType::integer(id), id.integer_bits() and id.integer_bounds(). MEDIUMINT uses I24 or U24. |
| DecimalType and DecimalArithmeticType | LogicalType::declare_decimal for SQL input and LogicalType::decimal for canonical precision and scale. Read decimal_parts(). The values::decimal module owns coefficients and arithmetic. |
| FloatingType and FloatingAccuracy | LogicalType::declare_floating for SQL syntax and computed_floating for computed results. |
| BitType and TemporalType | declare_bit handles SQL defaults. bit requires 1 through 64. Use DATE, YEAR, datetime, timestamp or time. Read fractional_seconds_precision(). |
| Calendar and optional epoch representations | Use the [checked time and decimal APIs](../values/README.md#rust-api-changes-for-time-and-decimal-values). The execution epoch is 2000-01-01. Clocks and Arrow exchange retain the Unix epoch. |
| CharacterType, TextType and BinaryStringType | LogicalType::char or varchar takes a character count and TextCollation. binary and varbinary take bytes. text and blob accept matching LOB IDs. Table limits are checked when declaring columns. |
| LogicalTypeId::lob_for_width | Use text_for_width(chars, charset) or blob_for_width(bytes). These helpers select tiers without changing SQL grammar. |
| Character-set unit width helper | Use LogicalType::max_bytes_per_unit() after resolving the input declaration. Numeric display widths are a binding decision. |
| ColumnKind::Utf8mb4 and Utf8mb4Char | Use ColumnKind::Varchar(rule) and Char(rule). The SQL adapter maps the rule to storage_row::ByteConstraint. The existing byte, integer and UTF-8 tags remain 1, 2 and 3. |
| EnumSetType | LogicalType::enumeration or set takes ordered labels and a collation. Borrow labels() from the declaration. SET supports 1 through 64 labels, ENUM supports 1 through 65535. |
| ExpressionType and BoundExprType | Borrow BoundExpr::return_type() for a resolved scalar. Use try_return_type() while binding. Read nullable() and collation_coercibility() separately. Inspect BoundParameter::Prepare for the expected type of an unbound parameter. |
| CastDeclaration::bind | Validates a CastSyntax. The bound CastOutput::Known owns the declaration and retains only the CastTarget options needed to distinguish spellings. Deferred inputs keep syntax until binding. |
| Column metadata on execution values | ColumnDesc contains logical_type and nullable. ColumnWidth belongs to binding and catalog display rules. RowLayout holds positional descriptors. SelectColumn carries presentation names. |
| Tuple constructors for constrained ScalarValueView variants | Use ScalarValue constructors, ScalarValueView::try_bytes, a value's view() or a vector's get(). Match named fields with a trailing rest pattern, for example ScalarValueView::Signed { value, id, .. }. |
| LogicalType::with_coercibility | Supply output ranks to values::arrow::schema_with_coercibility in projection order. Reuse the schema across batches. Read values::field_coercibility on import and reorder fields with their columns. |

A resolved SQL NULL has LogicalType::NULL. A null value in a declared I32
slot keeps LogicalType::I32. A parameter with an expected type can still
lack a bound value. A row constructor has one output per member.

For writing vectors, selections and Arrow ownership see
[Values and data chunks](../values/README.md).

## Package boundaries

- Build with default features disabled to expose only physical storage
  types. The [architecture checks](../server/architecture.rs) limit storage-row imports to
  the physical module even if another package enables logical declarations.
- The logical feature adds SQL declarations and positional row layouts.
  [charset](../charset/README.md) defines the UTF-8 names and C ordering.
- [values](../values/README.md) owns decimal arithmetic. Its runtime feature
  adds scalar values, vectors, data chunks and Arrow conversion.
