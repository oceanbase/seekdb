-- Run with psql 19 in a fresh database. Reconnect only after rolling back the fixtures.
\set ON_ERROR_STOP on
\pset format unaligned
\pset pager off
\encoding UTF8
\encoding
BEGIN;
CREATE SCHEMA meta;
SET search_path = meta, public;
CREATE TABLE t1 (id int PRIMARY KEY, k int DEFAULT 0, c varchar(32));
CREATE TABLE public.t1 (other_column text);
CREATE INDEX idx_t1 ON t1(k);
CREATE VIEW v1 AS SELECT id, k FROM t1;
CREATE VIEW vcheck AS SELECT * FROM t1 WHERE k > 0;
CREATE SEQUENCE s1;
CREATE DOMAIN my_domain AS int CHECK (VALUE > 0);
CREATE FUNCTION my_func(integer) RETURNS integer LANGUAGE SQL AS $$SELECT $1 + 1$$;
CREATE TABLE parent (k int) PARTITION BY RANGE (k);
CREATE TABLE child PARTITION OF parent FOR VALUES FROM (0) TO (10);

-- Compare object definitions and visibility, including defaults and indexes.
\d t1
\d+ t1
\d meta.t1
\d public.t1
\dt public.*
\d+ t1_pkey
\d+ idx_t1
\d+ v1
\d+ vcheck
\d+ s1
\d+ parent
\d+ child
\d
\dt
\dt meta.*
-- The x modifier expands this command only. The next listing is horizontal again.
\dtx t1
\dt t1
\dt+ t1
\di
\di+ idx_t1
\dv
\dv+ v1
\ds
\ds+ s1
\dn meta
\df my_func
\df+ my_func
\dfn my_func
\dD my_domain
\dD+ my_domain
\dT my_domain
\dT+ my_domain
\dp t1
\z t1
\dP
\dPi
\dPt
\dPn
\dP+ parent
\sf my_func(integer)
\sf+ my_func(integer)
\sv v1
\sv+ v1

-- Select stable objects and settings so changes to unrelated catalog rows do not affect the result.
\dtS pg_catalog.pg_class
\dvS pg_catalog.pg_roles
\d+ pg_catalog.pg_database
\d+ pg_catalog.pg_stat_activity
\dn+ meta
\du root
\dg+ root
\drg
\drds
\db
\l test
\dconfig+ search_path
\dA+
\dAc+ btree int4
\dAf+ btree int4
\dAo+ btree bool_ops
\dAp+ btree bool_ops
\dC+ boolean
\dc+
\dL+
\dO+ "C"
\do+ = integer integer
\da
\df+ abs integer
\dfa
\dfp
\dfw
\dft
\sf abs(integer)
\dT+ pg_catalog.int4
\dd
\ddp
\dm+
\dE+
\des+
\det+
\deu+
\dew+
\dF
\dFd+
\dFp
\dFt+
\dRp
\dRs+
\dX+
\dx
\dy+
\dl+
\lo_list

-- CSV must distinguish an empty string from NULL.
\copy t1 FROM stdin WITH (FORMAT csv, HEADER true)
id,k,c
1,1,"a,b"
2,2,""
3,3,
\.
\copy t1 TO stdout CSV HEADER
SELECT id, c IS NULL AS missing FROM t1 ORDER BY id;

-- Reapply the generated SQL without invoking an editor.
SELECT pg_get_functiondef('my_func(integer)'::regprocedure::oid)
\gexec
SELECT my_func(10) AS replayed;
ROLLBACK;

-- Query buffers, variables, control flow and noninteractive file I/O.
SELECT 1 AS do_not_run
\p
\r
SELECT 20 AS number
\gset saved_
\if false
\echo unexpected
\elif :{?saved_number}
SELECT :saved_number + 1 AS answer
\g
\else
\echo missing
\endif
\unset saved_number
\echo variable exists :{?saved_number}
SELECT 'SELECT 22 AS generated'
\gexec
SELECT 23 AS described
\gdesc
SELECT 24 AS expanded
\gx
SELECT 1 AS r, 2 AS c, 3 AS n
\crosstabview
SELECT 25 AS included
\w results/query.sql
\r
\i results/query.sql
\ir results/query.sql
\o results/message.sql
\qecho SELECT 26 AS redirected
\o
\i results/message.sql

-- Formatting options, including expanded output and automatic width selection.
\x on
SELECT 1 AS x, 2 AS y;
\x off
SELECT 3 AS x, 4 AS y;
\x
SELECT 5 AS x, 6 AS y;
\x auto
SELECT 7 AS x, 8 AS y;
\pset columns 12
\pset format aligned
SELECT 123456789 AS x, 987654321 AS y;
\pset columns 80
\x off
\a
\C title
\f ,
SELECT 9 AS x, 10 AS y;
\C
\f |
\H
\T class=sample
SELECT 9 AS x;
\T
\H
\pset format unaligned
\t on
SELECT 10 AS value;
\t off

-- Extended protocol and pipelining.
SELECT $1::int + 1 AS bound
\bind 10
\g
SELECT $1::int + 2 AS named
\parse stmt
\bind_named stmt 11
\g
\close_prepared stmt
\startpipeline
SELECT $1::int AS piped
\bind 14
\sendpipeline
\flushrequest
\syncpipeline
\getresults
\endpipeline

-- Reconnect to the same database. The transaction's objects must be gone.
\c -
SELECT current_database(), current_user, count(*) AS remaining
FROM pg_namespace WHERE nspname = 'meta';
\q
