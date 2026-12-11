# Effective dd_is_compatibility_cs/ci coverage on controlled SeekDB objects.
# InnoDB-only statistics/restart helpers and non-failing MDL waits are excluded.
--disable_warnings
drop database if exists ci_dictionary_matrix;
--enable_warnings
create database ci_dictionary_matrix;
use ci_dictionary_matrix;
select @@lower_case_table_names;
create table cached_table(i integer,key cached_key(i));
insert into cached_table values(1),(2),(3),(4),(5),(6),(7),(8),(9),(10),(11),(12),(13),(14),(15),(16),(17),(18),(19);
# Cardinality is an estimate; key identity and all other SHOW fields remain checked.
--replace_column 7 cardinality
show keys from cached_table where key_name like 'cached%';
create table latest_table(i integer,key latest_key(i));
insert into latest_table values(1),(2),(3),(4),(5),(6),(7),(8),(9),(10);
--replace_column 7 cardinality
show keys from latest_table where key_name like 'latest%';
show tables in mysql like 'tables';
show tables in mysql like '%tables%';
select table_name from information_schema.tables where table_name like 'tables' and table_schema like 'mysql' order by table_name collate utf8_general_ci;
select table_name from information_schema.tables where table_name like '%tables%' and table_schema like 'mysql' order by table_name collate utf8_general_ci;
select table_name from information_schema.tables where table_schema='no such schema';
select table_name as 'table_name' from information_schema.tables where table_schema='no such schema';
select table_name,if(create_time is null,'no create time','have create time') from information_schema.tables where table_name='cached_table' and table_schema=database();
--error 1347
create table character_set_copy like information_schema.character_sets;
create table character_set_copy as select * from information_schema.character_sets;
--disable_result_log
show create table character_set_copy;
--enable_result_log
select * from character_set_copy order by character_set_name;
drop table character_set_copy;
--error 1347
create table process_copy like information_schema.processlist;
--error 1146
show create table process_copy;
--error 1051
drop table process_copy;
select table_name from information_schema.tables where table_name like 'no_such_table';
select table_name as 'table_name' from information_schema.tables where table_name like 'no_such_table';
create table TAB_ci_upper(id int);
create table tab_ci_lower(id int);
select table_name from information_schema.tables where table_schema=database() and table_name like 'TAB_ci_%' order by table_name;
select TABLE_NAME from INFORMATION_SCHEMA.TABLES where TABLE_SCHEMA=database() and TABLE_NAME like 'tab_ci_%' order by TABLE_NAME;
create view metadata_view as select table_name from information_schema.tables where table_schema='ci_dictionary_matrix' and table_name not like 'INNODB%' and table_name not like 'ndb%' order by table_name collate utf8_general_ci;
--sorted_result
select * from metadata_view;
select count(*) as tables_view from INFORMATION_SCHEMA.TABLES where TABLE_SCHEMA='INFORMATION_SCHEMA' and TABLE_NAME='TABLES';
--error 1049
prepare ci_dictionary_bad from 'SHOW TABLES FROM ci_dictionary_missing';
--error 1243
execute ci_dictionary_bad;
prepare ci_dictionary_show from 'SHOW TABLES FROM ci_dictionary_matrix LIKE \'%table%\'';
execute ci_dictionary_show;
--error 1243
deallocate prepare ci_dictionary_bad;
deallocate prepare ci_dictionary_show;
create table correlated_table(c1 int,c2 int);
insert into correlated_table values(5,5);
create view correlated_view as select a.c1 as c1 from correlated_table a where exists(select b.c2 from correlated_table b where b.c2=a.c1);
select table_name,is_updatable from information_schema.views where table_name='correlated_view' and table_schema=database();
--error 1471
insert into correlated_view values(10);
--error 1288
update correlated_view set c1=25;
delete from correlated_view;
select * from correlated_table;
# Preserve the source SeekDB YES metadata contract; individual DML permissions are checked separately.
create view calculated_view as select c1+1 as a from correlated_table;
select table_name,is_updatable from information_schema.views where table_schema!='sys' and table_name='calculated_view' and table_schema=database() order by table_name;
use test;
drop database ci_dictionary_matrix;
