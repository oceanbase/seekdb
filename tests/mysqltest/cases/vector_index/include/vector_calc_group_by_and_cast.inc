drop table test1;

# group by pushdown
create table t1 (c1 int, c2 vector(3));
--disable_query_log
--let $count = 0
while($count < 2000)
{
  eval insert into t1(c1, c2) values ($count % 4, [$count % 4, $count % 4, $count % 4]);
  --inc $count
}
--enable_query_log

alter system minor freeze;
--source include/wait_minor_merge.inc

--disable_query_log
--let $count = 0
while($count < 3000)
{
  eval insert into t1(c1, c2) values ($count % 4, [$count % 4, $count % 4, $count % 4]);
  --inc $count
}
--enable_query_log

alter system major freeze;
--source include/wait_daily_merge.inc

--disable_query_log
call dbms_stats.gather_table_stats('VECTOR_TEST', 'T1', method_opt=>'for all columns size 64', estimate_percent=>100);
--enable_query_log

select c1,sum(c2),avg(c2),count(c2) from t1 group by c1;

# win func
drop table t1;
create table t1 (c1 date, c2 vector(3));
insert into t1 values ('2024-08-01', [0.1,0.1,0.1]), ('2024-08-02', [0.2,0.2,0.2]), ('2024-08-03', [0.3,0.3,0.3]), ('2024-08-04', [0.4,0.4,0.4]), ('2024-08-05', [0.5,0.5,0.5]), ('2024-08-06', [0.6,0.6,0.6]);
SELECT 
    c1,
    SUM(c2) OVER (
        ORDER BY c1
        ROWS BETWEEN 2 PRECEDING AND CURRENT ROW
    ) AS rolling_sum_3_days
FROM 
    t1;
SELECT 
    c1,
    SUM(c2) OVER (
        ORDER BY c1
        ROWS BETWEEN 2 PRECEDING AND CURRENT ROW
    ) AS rolling_sum_3_days
FROM 
    t1;

#########################################################################
# test cast
#########################################################################
--disable_warnings
drop table if exists t1;
--enable_warnings

create table t1(c1 int, c2 vector(3), c3 varchar(30), c4 char(30), c5 text, c6 blob(100), c7 varbinary(100), c8 mediumtext, c9 longtext, c10 tinyblob, c11 mediumblob, c12 longblob);
insert into t1 values(1, [0,1,2], "[0,1,2]", "[0,1,2]", "[0,1,1]", X'000000000000803F00000040', 0x000000000000803F00000040, "[0,1,1]", "[0,1,1]", 0x000000000000803F00000040, 0x000000000000803F00000040, 0x000000000000803F00000040);
select inner_product(c2, c3),inner_product(c2, c4),inner_product(c2, c5),inner_product(c2, c6),inner_product(c2, c7),inner_product(c2, c8),inner_product(c2, c9),inner_product(c2, c10),inner_product(c2, c11),inner_product(c2, c12) from t1;

#########################################################################
# complex test
#########################################################################
--disable_warnings
drop table if exists t2, tt0;
--enable_warnings

CREATE TABLE t2 (c1 int primary key, c2 vector(3),c3 vector(3) ,c4 vector(3));
insert into t2(c1,c2,c3,c4) values(1,'[1,1,2]','[2,2,3]','[1,3,2]');
insert into t2(c1,c2,c3,c4) values(2,'[1,0,3]','[1,0,3]','[2,3,2]');
insert into t2(c1,c2,c3,c4) values(3,'[-1,2,2]','[-3,2,3]','[4,3,3]');
insert into t2(c1,c2,c3,c4) values(4,'[-1,-2,-2]','[-4,2,3]',null);
insert into t2(c1,c2,c3,c4) values(5,'[-1,-3,-2]',null,'[2,3,1]');

create table tt0 as select c2+c3+c4 as c1, [1,2,3] + [2,3,4] as c2, sum(c2) as c3, avg(c3) as c4 from t2;
select * from tt0;
select sum(c1), avg(c1), count(c1), c1+c2+c3 from tt0;

drop table tt0;
create table tt0 as select c2+c3+c4 as c1, [1,2,3] + [2,3,4] as c2 from t2;
select * from tt0;
select sum(c1), avg(c1), count(c1), c1+c2 from tt0;

--disable_warnings
drop table if exists t2, tt0;
--enable_warnings

CREATE TABLE t2 (c1 int primary key, c2 vector(3),c3 vector(3) ,c4 vector(3));
insert into t2 values(1,'[1,1,2]','[2,2,3]','[1,3,2]');
insert into t2 values(2,'[1,0,3]','[1,0,3]','[2,3,2]');
insert into t2 values(3,'[-1,2,2]','[-3,2,3]','[4,3,3]');
insert into t2 values(4,'[-1,-2,-2]','[-4,2,3]',null);
insert into t2 values(5,'[-1,-3,-2]',null,'[2,3,1]');

CREATE TABLE tt0 (a1 int , a2 vector(3),a3 vector(3) ,a4 vector(3));
insert into tt0 select c1,c2,c3,c4 from t2;

select c1,c2,c3,c4,l2_distance(a3,c2) from t2 a right join tt0 b on l2_distance(c2,c3)=l2_distance(a3,a4)  order by l2_distance(a3,c2);
select c1 from t2 a right join tt0 b on a3=c2  order by l2_distance(a3,c2);

# case when
select count(c1), CASE WHEN l2_distance(c2, '[1,2,3]') > 1 THEN avg(c2) ELSE avg(c3) END as A from t2;
select count(c1), CASE WHEN l2_distance(c2, '[1,2,3]') < 1 THEN c2 ELSE sum(c3) END as A from t2;
select count(c1), CASE WHEN l2_distance(c2, '[1,2,3]') < 1 THEN [1,2,3] ELSE c3 END as A from t2;

# create table by win func
create table tt1 as SELECT avg(t2.c2) OVER (PARTITION BY t2.c1) AS avg_vector FROM t2;
select * from tt1;

#########################################################################
# test error
#########################################################################
--error 7600
insert into test values(2, [1,2], [1,2,3], [1,2,3,4], NULL);
--error 7600
select l2_distance('[1,2,3]', c3) from test;
--error 7600
select cosine_distance(c1, c3) from test;
--error 7600
select l2_distance(c1, c4) from test where id = 2;
--error 7600
select l2_distance(c3, c4) from test where id = 1;
--error 7600
select l2_distance(c1, [null]) from test;

--error 4152
select l2_distance(c1, [1,NULL,1]) from test;
--error 4152
select vector_norm(c4) from test;
--error 4152
select vector_dims(c4) from test;

--error 1210
select l2_distance('1,2,3', c1) from test;

--error 1235
insert into test values(1, 1, 1.0, 1, 1);
--error 1235
insert into t1(c2) values(l2_distance(null,null));
--error 1235
select sum([1,2]) from dual;
--error 1235
select avg([1,2]) from dual;

--error 7602
select l2_distance(c1, [[1,2],[1,2],[1,3]]) from test;
--error 7602
select c1 = [[1,2],[1,2],[1,3]] from test;
--error 7602
select c1 + [[1,2],[1,2],[1,3]] from test;

--error 5083
select c1 from test order by c1;
--error 5083
select c2 from test group by c1;
--error 5083
select c1 && c2 from test;
--error 5083
select [1,2,3] || [1,2,3];
--error 5083
select STDDEV(c1) from test;
--error 5083
select c1+1 from test;
--error 5083
select sum(c1*1) from test;
--error 5083
select [1,2,3] > [2,3,4];
--error 5083
select [1] / 3;

--error 1210
select inner_product(1, c1) from test;
--error 1210
