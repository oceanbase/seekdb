CREATE DATABASE regression_tbd
	ENCODING utf8 LC_COLLATE "C" LC_CTYPE "C" TEMPLATE template0;
ALTER DATABASE regression_tbd RENAME TO regression_utf8;
ALTER DATABASE regression_utf8 CONNECTION_LIMIT 123;

BEGIN;
ALTER DATABASE regression_utf8 RENAME TO regression_rename_rolled_back;
ROLLBACK;

-- Rollback frees reservations made after the savepoint, including released children.
BEGIN;
SAVEPOINT outer_rename;
SAVEPOINT inner_rename;
ALTER DATABASE regression_utf8 RENAME TO regression_temp;
RELEASE SAVEPOINT inner_rename;
ROLLBACK TO outer_rename;
ALTER DATABASE regression_utf8 RENAME TO regression_temp;
ALTER DATABASE regression_temp RENAME TO regression_utf8;
ALTER DATABASE regression_utf8 RENAME TO regression_final;
SELECT datname FROM pg_database WHERE datname = 'regression_final';
ROLLBACK;

CREATE ROLE regress_datdba_before;
CREATE ROLE regress_datdba_after;
ALTER DATABASE regression_utf8 OWNER TO regress_datdba_before;
-- fail, giving away a database needs CREATEDB
GRANT regress_datdba_after TO regress_datdba_before;
SET ROLE regress_datdba_before;
ALTER DATABASE regression_utf8 OWNER TO regress_datdba_after;
REASSIGN OWNED BY regress_datdba_before TO regress_datdba_after;
RESET ROLE;
ALTER ROLE regress_datdba_before CREATEDB;
SET ROLE regress_datdba_before;
REASSIGN OWNED BY regress_datdba_before TO regress_datdba_after;
RESET ROLE;
SELECT datdba::regrole FROM pg_database WHERE datname = 'regression_utf8';
ALTER DATABASE regression_utf8 OWNER TO regress_datdba_before;
REASSIGN OWNED BY regress_datdba_before TO regress_datdba_after;

DROP DATABASE regression_utf8;
DROP ROLE regress_datdba_before;
DROP ROLE regress_datdba_after;
