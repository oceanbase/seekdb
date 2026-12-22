BEGIN;
CREATE SCHEMA geo;
CREATE TYPE geo.geometry AS (srid int, wkb bytea);

CREATE FUNCTION geo.st_point(float8, float8) RETURNS geo.geometry
LANGUAGE SQL STRICT AS $$SELECT ROW(0, pg_catalog.pg_gis_st_point($1, $2))::geo.geometry$$;

CREATE FUNCTION geo.st_makepoint(float8, float8) RETURNS geo.geometry
LANGUAGE SQL STRICT AS $$SELECT ROW(0, pg_catalog.pg_gis_st_makepoint($1, $2))::geo.geometry$$;

CREATE FUNCTION geo.st_makepoint(float8, float8, float8) RETURNS geo.geometry
LANGUAGE SQL STRICT AS $$SELECT ROW(0, pg_catalog.pg_gis_st_makepoint($1, $2, $3))::geo.geometry$$;

CREATE FUNCTION geo.st_makeenvelope(float8, float8, float8, float8) RETURNS geo.geometry
LANGUAGE SQL STRICT AS $$SELECT ROW(0, pg_catalog.pg_gis_st_makeenvelope($1, $2, $3, $4))::geo.geometry$$;

CREATE FUNCTION geo.st_intersects(geo.geometry, geo.geometry) RETURNS boolean
LANGUAGE SQL STRICT AS $$SELECT pg_catalog.pg_gis_st_intersects(($1).srid, ($1).wkb, ($2).srid, ($2).wkb)$$;
COMMIT;
