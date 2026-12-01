enable_query_log;

select * from t1;
select * from t1 where a > -1;
select * from t1 where a = -1;
select * from t1 where a < -1;

select * from t1 where a > 0;
select * from t1 where a = 0;
select * from t1 where a < 0;

select * from t1 where a > 1;
select * from t1 where a = 2;
select * from t1 where a < 3;

drop table t1;

#
## pk: two fields
#

create table t1(a int, b int, c int, primary key(a,b));

# empty table
select * from t1;

select * from t1 where a > -1;
select * from t1 where a = -1;
select * from t1 where a < -1;
select * from t1 where a > 0;
select * from t1 where a = 0;
select * from t1 where a < 0;
select * from t1 where a > 1;
select * from t1 where a = 1;
select * from t1 where a < 1;

select * from t1 where a > -1 and b > -1;
select * from t1 where a = -1 and b = -1;
select * from t1 where a < -1 and b < -1;
select * from t1 where a > 0 and b > 0;
select * from t1 where a = 0 and b = 0;
select * from t1 where a < 0 and b < 0;
select * from t1 where a > 1 and b > 1;
select * from t1 where a = 1 and b = 1;
select * from t1 where a < 1 and b < 1;

select * from t1 where a > -1 and b < -1;
select * from t1 where a = -1 and b != -1;
select * from t1 where a < -1 and b > -1;
select * from t1 where a > 0 and b < 0;
select * from t1 where a = 0 and b != 0;
select * from t1 where a < 0 and b > 0;
select * from t1 where a > 1 and b < 1;
select * from t1 where a = 1 and b != 1;
select * from t1 where a < 1 and b > 1;
