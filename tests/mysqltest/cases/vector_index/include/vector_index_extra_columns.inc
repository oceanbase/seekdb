# 2025051300108963219，验证online ddl 设置 snapshot 表extra_info列nullable属性
--disable_warnings
drop table if exists t1;
--enable_warnings
set ob_enable_index_direct_select = 1;
create table t1(c1 varchar(10), c2 vector(50), c3  vector(3) ,c4 vector(50) as (c2),primary key(c1),vector index idx2(c2) with (distance=l2, type=hnsw, EXTRA_INFO_MAX_SIZE=1));
insert into t1(c1,c2,c3) values(10, array_range(1,51),'[0.203846,0.205289,0.880265]');
let $table_id = `select table_id from oceanbase.__all_table where table_name = 't1' and database_id = (select database_id from oceanbase.__all_database where database_name = 'test');`;
let $index_snapshot_data_table_idx = `select CONCAT('__idx_', $table_id , '_idx2_index_snapshot_data_table') from dual;`;

let $index_snapshot_table_id = query_get_value(select table_id from oceanbase.__all_table where table_name = '$index_snapshot_data_table_idx', table_id, 1);
--replace_regex /table_id = [0-9]*/table_id = DATA_TABLE_ID/g
eval select nullable from oceanbase.__all_column where table_id = $index_snapshot_table_id order by column_id;

ALTER TABLE t1 MODIFY c1 varchar(100);
insert into t1(c1,c2,c3) values(11, array_range(10001,10051),'[0.203846,0.205289,0.880265]');
let $new_table_id = `select table_id from oceanbase.__all_table where table_name = 't1' and database_id = (select database_id from oceanbase.__all_database where database_name = 'test');`;
let $new_index_snapshot_data_table_idx = `select CONCAT('__idx_', $new_table_id , '_idx2_index_snapshot_data_table') from dual;`;
let $new_index_snapshot_table_id = query_get_value(select table_id from oceanbase.__all_table where table_name = '$new_index_snapshot_data_table_idx', table_id, 1);
--replace_regex /table_id = [0-9]*/table_id = DATA_TABLE_ID/g
eval select nullable from oceanbase.__all_column where table_id = $new_index_snapshot_table_id order by column_id;

--disable_warnings
drop table if exists t1;
drop table if exists t1_post;
--enable_warnings
