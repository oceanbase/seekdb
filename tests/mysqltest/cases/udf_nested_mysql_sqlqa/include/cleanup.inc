# The fixture account owns routines in nxa; remove those before its definer.
--disable_query_log
connection default;
disconnect conn;
--disable_warnings
drop database if exists nxa;
drop user nxa;
--enable_warnings
purge recyclebin;
--enable_query_log
select count(*) as fixture_databases_remaining from information_schema.schemata where schema_name='nxa';
select count(*) as fixture_users_remaining from oceanbase.__all_user where user_name='nxa';
