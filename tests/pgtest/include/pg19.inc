# pg_regress session defaults. Each test uses a new session on a reusable worker.
# Fixtures come from test_setup.sql. SQLSTATE is checked even when an
# error interrupts a stream and its partial rows are not a result set.
SET TIME ZONE 'America/Los_Angeles';
SET DateStyle = 'Postgres, MDY';
SET IntervalStyle = 'postgres_verbose';
