-- PostgreSQL's spill settings and the database-level temporary-file counters.
-- Run with psql 19 in a fresh database.
\pset format unaligned
\pset pager off
\encoding UTF8
SHOW work_mem;
SHOW hash_mem_multiplier;
SHOW temp_file_limit;
SHOW temp_tablespaces;
SHOW default_tablespace;
SHOW log_temp_files;
SHOW track_io_timing;
SET hash_mem_multiplier = 1.5;
SHOW hash_mem_multiplier;
SET temp_file_limit = '1MB';
SHOW temp_file_limit;
SET temp_file_limit = -1;
SHOW temp_file_limit;
SET log_temp_files = 0;
SHOW log_temp_files;
-- Units are spelled as PostgreSQL spells them, and tablespaces must exist.
SET work_mem = '64KB';
SET temp_tablespaces = 'nowhere';
SET temp_tablespaces = 'pg_default';
SHOW temp_tablespaces;
RESET temp_tablespaces;
SET temp_file_limit = '4kB';
SELECT name, setting, unit, context, vartype, min_val, max_val FROM pg_settings WHERE name IN ('temp_file_limit', 'log_temp_files', 'track_io_timing', 'hash_mem_multiplier', 'temp_tablespaces', 'default_tablespace') ORDER BY name;
RESET temp_file_limit;
RESET log_temp_files;
-- pg_stat_database lists every database; a statement that spills adds
-- its files and bytes to the counters of its database.
SELECT datname FROM pg_stat_database ORDER BY datname;
SELECT temp_files AS files_before, temp_bytes AS bytes_before FROM pg_stat_database WHERE datname = current_database() \gset
CREATE TABLE files_t (k int, v text);
INSERT INTO files_t SELECT g, repeat('z', 200) FROM generate_series(1, 4000) AS g;
SET work_mem = '64kB';
SELECT count(*) FROM (SELECT v FROM files_t ORDER BY v OFFSET 0) AS s;
SELECT datname, temp_files - :files_before AS new_files, temp_bytes - :bytes_before > 0 AS more_bytes FROM pg_stat_database WHERE datname = current_database();
RESET work_mem;
DROP TABLE files_t;
