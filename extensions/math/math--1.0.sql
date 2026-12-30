CREATE FUNCTION native_add(float8, float8) RETURNS float8
AS 'MODULE_PATHNAME', 'add' LANGUAGE native IMMUTABLE STRICT;

CREATE FUNCTION native_sub(float8, float8) RETURNS float8
AS 'MODULE_PATHNAME', 'sub' LANGUAGE native IMMUTABLE STRICT;

CREATE FUNCTION native_in_range(float8, float8, float8) RETURNS boolean
AS 'MODULE_PATHNAME', 'in-range' LANGUAGE native IMMUTABLE STRICT;
