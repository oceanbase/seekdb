# Graph SQL admission tests

This suite runs with the SeekDB source CI. Use small fixtures to verify basic graph
DDL and metadata, vertex and edge identity, permissions, traversal, step output,
shortest paths, supported SQL forms, and focused regressions. The `walk`,
`shortest`, and `partition_access` cases provide small result checks for their
respective features.

Keep large inputs, combinations of graph and other SQL features, and multi-session
scenarios in the `seekdb_test` mysqltest graph suite. That suite owns the original
long-path, retrieval, high-degree, and index-combination regressions. Preserve a
small source case when it provides a useful admission check for the same feature.
