# UTF-8 and text comparison

This crate uses the Rust standard library. `CharacterSet` describes UTF-8.
Its SQL name is `utf8mb4`, with `utf8` and `utf8mb3` accepted as aliases.
Use `utf8_character_widths` for character-based operations.

## Comparing values

`TextCollation::C` orders validated text by its complete UTF-8 byte sequence.
Case, accents and Unicode normalization affect the result. When both operands
are fixed CHAR, `fixed_char_key` removes trailing U+0020. VARCHAR and TEXT
keep trailing spaces. Tabs and non-breaking spaces always participate.
Insensitive identifier lookup folds only ASCII letters.

```sql
SET NAMES utf8mb4 COLLATE C;
SELECT @@character_set_client, @@collation_connection, COLLATION('a');
SELECT 'A' < 'a', 'a' = 'a ', 'A' COLLATE "C" < 'a';
```

The first query returns `utf8mb4`, `C`, `C`. The second returns 1, 0, 1.
Clients reading charset and collation settings should expect names or SQL NULL.
A BINARY modifier on VARCHAR keeps text with C ordering. Byte strings have
no text collation. Their compatibility label is `binary` and the legacy
raw-byte marker is 63. Neither selects a text ordering.

## Moving an existing instance

The database catalog stores the canonical name C in SDB3. Table definitions
store C once in NTB6. Slot zero refers to that table default. Versioned NTB4
records validate their inner definition. A numeric ID or an implicit old
default cannot establish C ordering. Arrow Utf8 fields also require the
canonical name in their SQL metadata. Arrow Binary fields omit text metadata.

Start a separate instance with new defaults. Export from the original server,
review queries that depended on case folding or trailing spaces, then reload.
Rebuild and verify affected constraints and supported indexes before switching
clients. The native secondary index reader accepts signed integer keys.
Changing configuration or renaming a stored rule in place cannot reconstruct
the ordering of persisted keys.
