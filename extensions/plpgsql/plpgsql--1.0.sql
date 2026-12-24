CREATE FUNCTION plpgsql_call_handler() RETURNS language_handler
  LANGUAGE wasm AS 'MODULE_PATHNAME', 'call-handler';
CREATE FUNCTION plpgsql_inline_handler(internal) RETURNS void
  LANGUAGE wasm AS 'MODULE_PATHNAME', 'inline-handler';
CREATE FUNCTION plpgsql_validator(oid) RETURNS void
  LANGUAGE wasm AS 'MODULE_PATHNAME', 'validator';
CREATE TRUSTED LANGUAGE plpgsql
  HANDLER plpgsql_call_handler
  INLINE plpgsql_inline_handler
  VALIDATOR plpgsql_validator;
