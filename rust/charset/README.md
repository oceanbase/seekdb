# UTF-8 and text comparison

This crate uses the Rust standard library. CharacterSet identifies the UTF-8
encoding. Its SQL name is utf8mb4, with utf8 and utf8mb3 accepted as aliases.
Use utf8_character_widths for character-based operations.

TextCollation::C compares complete UTF-8 byte sequences. Only a CHAR comparison
removes trailing U+0020 from its keys. Identifier matching is a separate policy.
The compatibility marker 63 denotes bytes without a text collation.

Existing databases with older or implicit collations require an offline
migration into a new database with rebuilt text indexes and constraints.
