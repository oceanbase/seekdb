These two fixed rows match source_docs in file_import_formats.test. JSONL uses
UTF-8 and JSON escaping; Parquet contains required INT64 id and UTF8 BYTE_ARRAY
title columns in a single row group, with uncompressed PLAIN DataPageV1 pages.
The second title contains a quote and an embedded newline. The base64 wrapper
keeps the binary fixture reviewable and is decoded by prepare_file_data.py.
CSV is separately produced by the database's supported COPY ... FORMAT CSV.
JSONL and Parquet export are not required by this import regression.

JSONL also includes tags/ACL arrays and nested metadata objects, including empty
containers. File SQL preserves these as JSON text for insertion into JSON columns.
Parquet remains a two-column id/title fixture.
