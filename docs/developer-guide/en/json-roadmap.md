# JSON and JSONPath compatibility

Applications using the PostgreSQL 19 protocol should be able to store, modify,
index and query documents with the same observable results as PostgreSQL 19.
Compare types, values, cardinality, specified order, NULL semantics, SQLSTATE
and transaction effects with equivalent parameters, encoding and time zone.
The references are the [PostgreSQL JSON types](https://www.postgresql.org/docs/19/datatype-json.html),
[functions and operators](https://www.postgresql.org/docs/19/functions-json.html)
and the [pinned regression suite](../../../tests/pg_regress/UPSTREAM_VERSION).

## Delivery and acceptance

| Stage | User-visible capability | Evidence |
| --- | --- | --- |
| P0 | JSON preserves input text and duplicate keys. JSONB canonicalizes objects, keeps the last duplicate and preserves numeric precision. Text and bound inputs round-trip through casts, storage and restart. | Check Unicode, escapes, numeric limits, duplicate keys and SQL NULL versus JSON null. |
| P1 | The jsonpath type, all five jsonb_path functions and their five time-zone-aware variants, @? and @@ share one definition of path expressions. Both GIN operator classes return the same rows as a sequential scan. | Run jsonpath, jsonpath_encoding and jsonb_jsonpath, plus targeted SQL, index and resource tests. |
| P2 | Read, update, insert, delete, concatenate, compare, construct, aggregate and expand documents. Convert records and support subscripting, containment, existence, B-tree, hash and GIN lookups. | Run json, json_encoding and jsonb. Compare scans after updates, deletes and rollback. |
| P3 | SQL/JSON constructors, aggregates, predicates, JSON_EXISTS, JSON_VALUE and JSON_QUERY support variables, output types and empty/error policies. | Run sqljson and sqljson_queryfuncs. |
| P4 | JSON_TABLE exposes typed columns and nested row patterns using the same path and conversion rules. | Run sqljson_jsontable and check lateral references and nesting. |

The first delivery covers P1 and its P0 prerequisites. Implement PostgreSQL
path syntax and execution here. Reuse general-purpose codecs and existing
numeric, text, regex and date operations where their semantics fit. Avoid
introducing a second JSONPath evaluator. Choose internal representations
using measurements on new deployments.

## P1 completion criteria

- Exercise members, variables, wildcard and recursive traversal, subscript
  expressions, ranges, filters, three-valued logic, arithmetic, regular
  expressions and item methods. Preserve scale, order and repeated results.
- Verify defaults, named arguments, prepared queries, set-returning functions
  in SELECT and FROM, lax and strict, silent errors, recovery, UTC and a zone
  with daylight saving transitions. Check volatility and index eligibility.
- Check plans and heap rechecks with jsonb_ops and jsonb_path_ops. Fall back
  to a full scan when no necessary condition can be extracted.
- Compare small-document throughput, large-array first hit and miss, deep
  nesting, repeated results and long strings. Record latency and peak memory
  on equivalent workloads. Cancellation and memory errors must propagate
  even in silent mode. Check that a subsequent statement can run.
- Run upstream tests unchanged. Track every difference with a reproducer.
  Resolve differences in observable behavior. Report diagnostic wording
  and presentation differences separately and keep the original test status.
  Check downstream pg044_json_empty_array_comparison and record the tested
  revision, job results or a justified skip.
