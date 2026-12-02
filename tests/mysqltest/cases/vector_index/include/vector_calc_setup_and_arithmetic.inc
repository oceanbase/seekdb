insert into test values(1, [1,-1,1], '[1,2,-3]', array(1,2,3,4), array(1,2,3));
insert into test values(2, [2.2,2.3,2.4], '[-1.5,2.566,3.44]', array(1,2,3,4), array(1,2,3,4));
insert into test values(3, [3.55,3.66,3.777], '[1.123,2,3]', array(1,2,3,4), array(1,NULL,3));
insert into test values(1, [-1.1122,2.3322,3], NULL, [2.22,3.33,45.55, 3.2], '[11.1,2,3]');

create table test1 (id int, c1 vector(3)) partition by hash(id) partitions 2;
insert into test1 values(1, [1,1,1]);
insert into test1 values(2, [2.2,2.3,2.4]);
insert into test1 values(3, [3.55,3.66,3.777]);
insert into test1 values(1, [1.1122,2.3322,3]);

#########################################################################
# test distance
#########################################################################

select l2_distance([1,-1,1], [1,2,-3]), l2_distance('[1,-1,1]', [1,2,-3]), vector_distance('[1,-1,1]', [1,2,-3], euclidean);
select cosine_distance([1,2,3], NULL), inner_product(NULL, '[1,2,3]'), inner_product(NULL, NULL), vector_distance(NULL, NULL, manhattan);
select cosine_distance([1,2,3], NULL), negative_inner_product(NULL, '[1,2,3]'), negative_inner_product(NULL, NULL), vector_distance(NULL, NULL, manhattan);
select cosine_distance([1,2,3], '[0,0,0]');

select c1, c2, l1_distance(c1, c2), l1_distance([1,1,1], '[1,2,3]'), vector_distance([1,1,1], c2, manhattan) from test;
select c1, c2, l1_distance(c2, NULL), vector_distance(NULL, c2, manhattan) from test;
--replace_numeric_round 4
select c1, c2, l2_distance(c1, c2), l2_distance(c1, '[1,2,3]'), l2_distance([1,1,1], c2), vector_distance([1,1,1], c2, euclidean) from test;
select c1, c2, cosine_distance([1,1,1], [1,2,3]), cosine_distance(c1, [1,2,3]), cosine_distance(c2, '[1,1,1]'), vector_distance(c2, '[1,1,1]', cosine) from test;
--replace_numeric_round 4
select c1, c2, inner_product(c1, '[1,2,3]'), inner_product('[1,1,1]', '[1,2,3]'), inner_product('[1,1,1]', c2), vector_distance('[1,1,1]', c2, dot) from test;
--replace_numeric_round 4
select c1, c2, negative_inner_product(c1, '[1,2,3]'), negative_inner_product('[1,1,1]', '[1,2,3]'), negative_inner_product('[1,1,1]', c2), vector_distance('[1,1,1]', c2, dot) from test;
--replace_numeric_round 4
select c1, c4, l2_distance(c1, c4) from test where id = 1;
select c3, c4, l2_distance(c3, c4) from test where id = 2;

--replace_numeric_round 4
select c1, l2_distance(c1, '[1,1,1]') from test group by l2_distance(c1, '[1,1,1]');
--replace_numeric_round 4
select c1, l2_distance(c1, '[1,1,1]') from test where l2_distance(c1, '[1,1,1]') < 100;
--replace_numeric_round 4
select l2_distance(c1, '[1,1,1]') + cosine_distance(c2, '[1,2,3]') from test;

--replace_numeric_round 4
select c1, l2_distance(c1, '[1,1,1]') from test1;
select test1.id, test1.c1, test.c1, l2_distance(test1.c1, test.c1) from test1,test where test1.id = test.id and test.id = 2;
select /*+parallel(2)*/test1.id, test1.c1, test.c1, l2_distance(test1.c1, test.c1) from test1,test where test1.id = test.id and test.id = 2;
select test1.id, test1.c1, test.c1, l2_distance(test1.c1, test.c1) from test1,test where test1.id = test.id and test.id = 2;

#########################################################################
# test arith (+/-/*)
#########################################################################

select [1,2,3] + '[1.12,1000.0001, -1.2222]', [1,2,3] - NULL, '[1.2,0.221,0.666]' * [1.11,3.33,5.55], NULL + [11,13.3,2,1.2];
select c1, c2, c1 + [1.5,2.3,3.3], [3.3,55.55,66.66] - c2, c2 * c1 from test;
select c1 / 0, [2,3,4] + [1,2,3] from test;

select c1 + [1,1,1] from test1;
select test1.c1, test.c1, test1.c1+test.c1 from test1,test where test1.id = test.id && test.id = 2;
select /*+parallel(2)*/test1.c1, test.c1, test1.c1+test.c1 from test1,test where test1.id = test.id && test.id = 2;
select test1.c1, test.c1, test1.c1+test.c1 from test1,test where test1.id = test.id && test.id = 2;

# need fix
#select [1,2,3] + '[1.12,1000.0001, -1.2222]', [1,2,3] - NULL, '[1.2,0.221,0.666]' * [1.11,3.33,5.55], NULL + [11,13.3,2,1.2];
#select c1, c2, c1 + [1.5,2.3,3.3], [3.3,55.55,66.66] - c2, c2 * c1 from test;
#select c1 / 0, [2,3,4] + [1,2,3] from test;

#########################################################################
