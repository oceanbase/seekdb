#!/usr/bin/env bash
# Run against an isolated server with the PostgreSQL 19 client tools on PATH.
# Set PGHOST, PGPORT, PGUSER and PGDATABASE to a maintenance connection
# with permission to create databases. Use normal libpq authentication.
set -euo pipefail
: "${PGDATABASE:?set PGDATABASE to an isolated maintenance database}"

work=$(mktemp -d)
source_db="dump_source_${BASHPID}_${RANDOM}"
target_db="dump_target_${BASHPID}_${RANDOM}"
created=()

sql() {
    psql -X -w -qAt -v ON_ERROR_STOP=1 "$@"
}

cleanup() {
    for db in "${created[@]}"; do
        sql -c "DROP DATABASE $db" || echo "Could not drop $db" >&2
    done
    rm -rf -- "$work"
}
trap cleanup EXIT

for db in "$source_db" "$target_db"; do
    sql -c "CREATE DATABASE $db"
    created+=("$db")
done

sql -d "$source_db" <<'SQL'
GRANT CREATE ON SCHEMA public TO pg_write_all_data;
CREATE SCHEMA biz;
COMMENT ON SCHEMA biz IS 'application data';
CREATE DOMAIN biz.positive AS integer CHECK (VALUE > 0);
CREATE TYPE biz.state AS ENUM ('pending', 'done');
CREATE FUNCTION biz.bump(x integer) RETURNS integer LANGUAGE SQL RETURN x + 1;
ALTER FUNCTION biz.bump(integer) COST 9;
CREATE FUNCTION biz.bump_value() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.v := NEW.v + 1;
    RETURN NEW;
END;
$$;
CREATE TABLE biz.examples(v integer);
CREATE TRIGGER bump BEFORE INSERT ON biz.examples
    FOR EACH ROW EXECUTE FUNCTION biz.bump_value();
INSERT INTO biz.examples VALUES (40);
CREATE TABLE biz.account (
    id bigint GENERATED ALWAYS AS IDENTITY (SEQUENCE NAME biz.account_ids) PRIMARY KEY,
    label text UNIQUE NOT NULL
);
CREATE TABLE biz.task (
    id serial PRIMARY KEY,
    ref bigint REFERENCES biz.account(id),
    qty biz.positive,
    state biz.state DEFAULT 'pending',
    "select" text
);
CREATE INDEX task_idx ON biz.task ("select") WHERE ref IS NOT NULL;
INSERT INTO biz.account(label) VALUES ('one');
INSERT INTO biz.task(ref, qty, "select") VALUES (1, 3, E'tab\there'), (1, NULL, NULL);
CREATE VIEW biz.names AS SELECT id, state FROM biz.task;
ALTER TABLE biz.task ENABLE ROW LEVEL SECURITY;
CREATE POLICY see ON biz.task FOR SELECT USING (id > 0);
GRANT SELECT ON biz.task TO PUBLIC;
SQL

pg_dump -w -Fc -f "$work/backup" "$source_db"
pg_restore -w --exit-on-error -d "$target_db" "$work/backup"

sql -d "$target_db" > "$work/actual" <<'SQL'
SELECT pg_get_userbyid(nspowner),
       has_schema_privilege('pg_read_all_data', oid, 'CREATE'),
       has_schema_privilege('pg_write_all_data', oid, 'CREATE')
FROM pg_namespace WHERE nspname = 'public';
SELECT obj_description('biz'::regnamespace, 'pg_namespace');
SELECT id, state FROM biz.names ORDER BY id;
SELECT procost FROM pg_proc WHERE oid = 'biz.bump(integer)'::regprocedure;
SELECT biz.bump(qty), "select" = E'tab\there' FROM biz.task WHERE id = 1;
SELECT qty IS NULL, "select" IS NULL FROM biz.task WHERE id = 2;
SELECT pg_get_serial_sequence('biz.account','id');
SELECT polname, relrowsecurity, relacl IS NOT NULL
FROM pg_policy JOIN pg_class ON polrelid = pg_class.oid WHERE polrelid = 'biz.task'::regclass;
SELECT count(*) FROM pg_constraint WHERE conrelid = 'biz.task'::regclass AND contype = 'f';
SELECT 'biz.task_idx'::regclass;
SELECT v FROM biz.examples;
INSERT INTO biz.examples VALUES (41) RETURNING v;
INSERT INTO biz.account(label) VALUES ('two') RETURNING id;
INSERT INTO biz.task(ref, qty) VALUES (2, 5) RETURNING id;
SQL

diff -u - "$work/actual" <<'EXPECTED'
pg_database_owner|f|t
application data
1|pending
2|pending
9
4|t
t|t
biz.account_ids
see|t|t
1
biz.task_idx
41
42
2
3
EXPECTED
