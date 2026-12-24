#owner: wumengjie.wmj
#owner group: shenzhen
--echo # Vector Index Filter Test

alter system set vector_memory_limit = 0;
sleep 1;

--disable_warnings
drop table if exists t1;
--enable_warnings

create table t1(c1 int, c2 int, c3 vector(3), primary key(c1), vector index idxv(c3) with (distance=L2, type=hnsw, lib=vsag, m=20, ef_construction=200, ef_search=200, extra_info_max_size=512))
PARTITION BY RANGE (c1) (
PARTITION p0 VALUES LESS THAN (20),
PARTITION p1 VALUES LESS THAN (40),
PARTITION p2 VALUES LESS THAN (70),
PARTITION p3 VALUES LESS THAN (400),
PARTITION pMax VALUES LESS THAN MAXVALUE
);

create index idx1 on t1(c2);

insert into t1 values(1, 90, '[0.203846,0.205289,0.880265]');
insert into t1 values(2, 98,'[0.484526,0.669954,0.986755]');
insert into t1 values(3, 80,'[0.327936,0.048756,0.084670]');
insert into t1 values(4, 75,'[0.148869,0.878546,0.028024]');
insert into t1 values(5, 8,'[0.334970,0.857377,0.886132]');
insert into t1 values(6, 9,'[0.117582,0.302352,0.471198]');
insert into t1 values(7, 19,'[0.551185,0.231134,0.075354]');
insert into t1 values(8, 39,'[0.185221,0.315131,0.558301]');
insert into t1 values(9, 58,'[0.928764,0.254038,0.272721]');
insert into t1 values(10, 62,'[0.345999,0.254102,0.950869]');
insert into t1 values(11, 35,'[0.102417,0.769097,0.655852]');
insert into t1 values(12, 41,'[0.260019,0.176781,0.252475]');
insert into t1 values(13, 36,'[0.727582,0.167779,0.383390]');
insert into t1 values(14, 1,'[0.440073,0.998299,0.178305]');
insert into t1 values(15, 92,'[0.593148,0.156687,0.351126]');
insert into t1 values(16, 53,'[0.995789,0.761186,0.830773]');
insert into t1 values(17, 45,'[0.538628,0.082426,0.083695]');
insert into t1 values(18, 7,'[0.515894,0.188949,0.420311]');
insert into t1 values(19, 23,'[0.329709,0.892973,0.850152]');
insert into t1 values(30, 74,'[0.055008,0.893954,0.445311]');
insert into t1 values(31, 61,'[0.271288,0.969836,0.899836]');
insert into t1 values(32, 35,'[0.050261,0.845356,0.877143]');
insert into t1 values(33, 88,'[0.802323,0.671325,0.694353]');
insert into t1 values(34, 54,'[0.003465,0.902425,0.745576]');
insert into t1 values(35, 15,'[0.488643,0.217055,0.257016]');
insert into t1 values(36, 83,'[0.646577,0.103579,0.802476]');
insert into t1 values(37, 56,'[0.318426,0.707079,0.196895]');
insert into t1 values(38, 19,'[0.983855,0.265534,0.566591]');
insert into t1 values(39, 77,'[0.957104,0.729224,0.092537]');
insert into t1 values(50, 23,'[0.495983,0.556285,0.986712]');
insert into t1 values(51, 68,'[0.956373,0.549782,0.493153]');
insert into t1 values(52, 37,'[0.470215,0.788596,0.534499]');
insert into t1 values(53, 46,'[0.660493,0.373283,0.755029]');
insert into t1 values(54, 79,'[0.100299,0.676867,0.970798]');
insert into t1 values(55, 13,'[0.802192,0.079942,0.627571]');
insert into t1 values(56, 29,'[0.109255,0.865682,0.368419]');
insert into t1 values(57, 70,'[0.589309,0.026667,0.665149]');
insert into t1 values(58, 38,'[0.769838,0.006709,0.233108]');
insert into t1 values(59, 57,'[0.731215,0.949661,0.397933]');
insert into t1 values(70, 48,'[0.735541,0.670776,0.903237]');
insert into t1 values(71, 94,'[0.880265,0.824340,0.615737]');
insert into t1 values(72, 62,'[0.903237,0.447223,0.232028]');
insert into t1 values(73, 25,'[0.084670,0.389642,0.970982]');
insert into t1 values(74, 58,'[0.028024,0.326642,0.044912]');
insert into t1 values(75, 34,'[0.886132,0.668270,0.983913]');
insert into t1 values(76, 73,'[0.471198,0.248725,0.315868]');
insert into t1 values(77, 20,'[0.075354,0.230557,0.248149]');
insert into t1 values(78, 76,'[0.558301,0.543172,0.335010]');
insert into t1 values(79, 49,'[0.272721,0.648755,0.966464]');
insert into t1 values(90, 57,'[0.950869,0.275233,0.844568]');

select * from t1 order by l2_distance(c3, [0.428146,0.408760,0.765300]) APPROXIMATE limit 10;

# 多 rowkey
--disable_warnings
drop table if exists t1;
--enable_warnings

create table t1(c1 int, c2 int, c3 vector(3), primary key(c2, c1), vector index idxv(c3) with (distance=L2, type=hnsw, lib=vsag, m=20, ef_construction=200, ef_search=200, extra_info_max_size=512))
PARTITION BY RANGE (c1) (
PARTITION p0 VALUES LESS THAN (20),
PARTITION p1 VALUES LESS THAN (40),
PARTITION p2 VALUES LESS THAN (70),
PARTITION p3 VALUES LESS THAN (400),
PARTITION pMax VALUES LESS THAN MAXVALUE
);

create index idx1 on t1(c2);

insert into t1 values(1, 90, '[0.203846,0.205289,0.880265]');
insert into t1 values(2, 98,'[0.484526,0.669954,0.986755]');
insert into t1 values(3, 80,'[0.327936,0.048756,0.084670]');
insert into t1 values(4, 75,'[0.148869,0.878546,0.028024]');
insert into t1 values(5, 8,'[0.334970,0.857377,0.886132]');
insert into t1 values(6, 9,'[0.117582,0.302352,0.471198]');
insert into t1 values(7, 19,'[0.551185,0.231134,0.075354]');
insert into t1 values(8, 39,'[0.185221,0.315131,0.558301]');
insert into t1 values(9, 58,'[0.928764,0.254038,0.272721]');
insert into t1 values(10, 62,'[0.345999,0.254102,0.950869]');
insert into t1 values(11, 35,'[0.102417,0.769097,0.655852]');
insert into t1 values(12, 41,'[0.260019,0.176781,0.252475]');
insert into t1 values(13, 36,'[0.727582,0.167779,0.383390]');
insert into t1 values(14, 1,'[0.440073,0.998299,0.178305]');
insert into t1 values(15, 92,'[0.593148,0.156687,0.351126]');
insert into t1 values(16, 53,'[0.995789,0.761186,0.830773]');
insert into t1 values(17, 45,'[0.538628,0.082426,0.083695]');
insert into t1 values(18, 7,'[0.515894,0.188949,0.420311]');
insert into t1 values(19, 23,'[0.329709,0.892973,0.850152]');
insert into t1 values(30, 74,'[0.055008,0.893954,0.445311]');
insert into t1 values(31, 61,'[0.271288,0.969836,0.899836]');
insert into t1 values(32, 35,'[0.050261,0.845356,0.877143]');
insert into t1 values(33, 88,'[0.802323,0.671325,0.694353]');
insert into t1 values(34, 54,'[0.003465,0.902425,0.745576]');
insert into t1 values(35, 15,'[0.488643,0.217055,0.257016]');
insert into t1 values(36, 83,'[0.646577,0.103579,0.802476]');
insert into t1 values(37, 56,'[0.318426,0.707079,0.196895]');
insert into t1 values(38, 19,'[0.983855,0.265534,0.566591]');
insert into t1 values(39, 77,'[0.957104,0.729224,0.092537]');
insert into t1 values(50, 23,'[0.495983,0.556285,0.986712]');
insert into t1 values(51, 68,'[0.956373,0.549782,0.493153]');
insert into t1 values(52, 37,'[0.470215,0.788596,0.534499]');
insert into t1 values(53, 46,'[0.660493,0.373283,0.755029]');
insert into t1 values(54, 79,'[0.100299,0.676867,0.970798]');
insert into t1 values(55, 13,'[0.802192,0.079942,0.627571]');
insert into t1 values(56, 29,'[0.109255,0.865682,0.368419]');
insert into t1 values(57, 70,'[0.589309,0.026667,0.665149]');
insert into t1 values(58, 38,'[0.769838,0.006709,0.233108]');
insert into t1 values(59, 57,'[0.731215,0.949661,0.397933]');
insert into t1 values(70, 48,'[0.735541,0.670776,0.903237]');
insert into t1 values(71, 94,'[0.880265,0.824340,0.615737]');
insert into t1 values(72, 62,'[0.903237,0.447223,0.232028]');
insert into t1 values(73, 25,'[0.084670,0.389642,0.970982]');
insert into t1 values(74, 58,'[0.028024,0.326642,0.044912]');
insert into t1 values(75, 34,'[0.886132,0.668270,0.983913]');
insert into t1 values(76, 73,'[0.471198,0.248725,0.315868]');
insert into t1 values(77, 20,'[0.075354,0.230557,0.248149]');
insert into t1 values(78, 76,'[0.558301,0.543172,0.335010]');
insert into t1 values(79, 49,'[0.272721,0.648755,0.966464]');
insert into t1 values(90, 57,'[0.950869,0.275233,0.844568]');

select * from t1 order by l2_distance(c3, [0.428146,0.408760,0.765300]) APPROXIMATE limit 10;

# 后建索引
--disable_warnings
drop table if exists t1_post;
--enable_warnings
create table t1_post(c1 int, c2 vector(10), primary key(c1)) PARTITION BY KEY(c1) partitions 16;
insert into t1_post values(1, '[0.203846,0.205289,0.880265,0.824340,0.615737,0.496899,0.983632,0.865571,0.248373,0.542833]');
insert into t1_post values(2, '[0.735541,0.670776,0.903237,0.447223,0.232028,0.659316,0.765661,0.226980,0.579658,0.933939]');
insert into t1_post values(3, '[0.327936,0.048756,0.084670,0.389642,0.970982,0.370915,0.181664,0.940780,0.013905,0.628127]');
insert into t1_post values(4, '[0.148869,0.878546,0.028024,0.326642,0.044912,0.144034,0.717580,0.442633,0.637534,0.633993]');
insert into t1_post values(5, '[0.334970,0.857377,0.886132,0.668270,0.983913,0.418145,0.208459,0.190118,0.959676,0.796483]');
insert into t1_post values(6, '[0.117582,0.302352,0.471198,0.248725,0.315868,0.717533,0.028496,0.710370,0.007130,0.710913]');
insert into t1_post values(7, '[0.551185,0.231134,0.075354,0.230557,0.248149,0.383390,0.483179,0.238120,0.289662,0.970101]');
insert into t1_post values(8, '[0.185221,0.315131,0.558301,0.543172,0.335010,0.556101,0.595842,0.168794,0.567442,0.062338]');
insert into t1_post values(9, '[0.928764,0.254038,0.272721,0.648755,0.966464,0.200054,0.093298,0.901419,0.676738,0.122339]');
insert into t1_post values(10, '[0.345999,0.254102,0.950869,0.275233,0.844568,0.215723,0.302821,0.563644,0.811224,0.175574]');

create vector index idx1 on t1_post(c2) with (distance=l2, type=hnsw, lib=vsag ,EXTRA_INFO_MAX_SIZE=512);
select * from t1_post order by l2_distance(c2, [0.185221,0.315131,0.558301,0.543172,0.335010,0.556101,0.595842,0.168794,0.567442,0.062338]) APPROXIMATE limit 5;

# test show create table
## 随表建
### hnsw
--disable_warnings
drop table if exists t1;
--enable_warnings
create table t1(c1 int, c2 vector(10), primary key(c1), vector index idx1(c2) with (distance=l2, type=hnsw, lib=vsag));
show create table t1;

--disable_warnings
drop table if exists t1;
--enable_warnings
create table t1(c1 int, c2 vector(10), primary key(c1), vector index idx1(c2) with (distance=l2, type=hnsw, lib=vsag)) PARTITION BY KEY(c1) partitions 16;
show create table t1;

### hnsw extra_info
--disable_warnings
drop table if exists t1;
--enable_warnings
create table t1(c1 int, c2 vector(10), primary key(c1), vector index idx1(c2) with (distance=l2, type=hnsw, lib=vsag, EXTRA_INFO_MAX_SIZE=512));
show create table t1;

--disable_warnings
drop table if exists t1;
--enable_warnings
create table t1(c1 int, c2 vector(10), primary key(c1), vector index idx1(c2) with (distance=l2, type=hnsw, lib=vsag, EXTRA_INFO_MAX_SIZE=512))  PARTITION BY KEY(c1) partitions 16;
show create table t1;

### ivf
--disable_warnings
drop table if exists t1;
--enable_warnings
create table t1(c1 int, c2 vector(10), primary key(c1), vector index idx1(c2) with (distance=l2, type=ivf_flat));
show create table t1;

--disable_warnings
drop table if exists t1;
--enable_warnings
create table t1(c1 int, c2 vector(10), primary key(c1), vector index idx1(c2) with (distance=l2, type=ivf_flat)) PARTITION BY KEY(c1) partitions 16;
show create table t1;

## 后建索引
### hnsw
--disable_warnings
drop table if exists t1_post;
--enable_warnings
create table t1_post(c1 int, c2 vector(10), primary key(c1));
insert into t1_post values(1, '[0.203846,0.205289,0.880265,0.824340,0.615737,0.496899,0.983632,0.865571,0.248373,0.542833]');
insert into t1_post values(2, '[0.735541,0.670776,0.903237,0.447223,0.232028,0.659316,0.765661,0.226980,0.579658,0.933939]');
insert into t1_post values(3, '[0.327936,0.048756,0.084670,0.389642,0.970982,0.370915,0.181664,0.940780,0.013905,0.628127]');
create vector index idx1 on t1_post(c2) with (distance=l2, type=hnsw, lib=vsag);
show create table t1_post;

--disable_warnings
drop table if exists t1_post;
--enable_warnings
create table t1_post(c1 int, c2 vector(10), primary key(c1)) PARTITION BY KEY(c1) partitions 16;
insert into t1_post values(1, '[0.203846,0.205289,0.880265,0.824340,0.615737,0.496899,0.983632,0.865571,0.248373,0.542833]');
insert into t1_post values(2, '[0.735541,0.670776,0.903237,0.447223,0.232028,0.659316,0.765661,0.226980,0.579658,0.933939]');
insert into t1_post values(3, '[0.327936,0.048756,0.084670,0.389642,0.970982,0.370915,0.181664,0.940780,0.013905,0.628127]');
create vector index idx1 on t1_post(c2) with (distance=l2, type=hnsw, lib=vsag);
show create table t1_post;

### hnsw extra_info
--disable_warnings
drop table if exists t1_post;
--enable_warnings
create table t1_post(c1 int, c2 vector(10), primary key(c1));
insert into t1_post values(1, '[0.203846,0.205289,0.880265,0.824340,0.615737,0.496899,0.983632,0.865571,0.248373,0.542833]');
insert into t1_post values(2, '[0.735541,0.670776,0.903237,0.447223,0.232028,0.659316,0.765661,0.226980,0.579658,0.933939]');
insert into t1_post values(3, '[0.327936,0.048756,0.084670,0.389642,0.970982,0.370915,0.181664,0.940780,0.013905,0.628127]');
create vector index idx1 on t1_post(c2) with (distance=l2, type=hnsw, lib=vsag, EXTRA_INFO_MAX_SIZE=512);
show create table t1_post;

--disable_warnings
drop table if exists t1_post;
--enable_warnings
create table t1_post(c1 int, c2 vector(10), primary key(c1)) PARTITION BY KEY(c1) partitions 16;
insert into t1_post values(1, '[0.203846,0.205289,0.880265,0.824340,0.615737,0.496899,0.983632,0.865571,0.248373,0.542833]');
insert into t1_post values(2, '[0.735541,0.670776,0.903237,0.447223,0.232028,0.659316,0.765661,0.226980,0.579658,0.933939]');
insert into t1_post values(3, '[0.327936,0.048756,0.084670,0.389642,0.970982,0.370915,0.181664,0.940780,0.013905,0.628127]');
create vector index idx1 on t1_post(c2) with (distance=l2, type=hnsw, lib=vsag, EXTRA_INFO_MAX_SIZE=512);
show create table t1_post;

### ivf
--disable_warnings
drop table if exists t1_post;
--enable_warnings
create table t1_post(c1 int, c2 vector(10), primary key(c1));
insert into t1_post values(1, '[0.203846,0.205289,0.880265,0.824340,0.615737,0.496899,0.983632,0.865571,0.248373,0.542833]');
insert into t1_post values(2, '[0.735541,0.670776,0.903237,0.447223,0.232028,0.659316,0.765661,0.226980,0.579658,0.933939]');
insert into t1_post values(3, '[0.327936,0.048756,0.084670,0.389642,0.970982,0.370915,0.181664,0.940780,0.013905,0.628127]');
create vector index idx1 on t1_post(c2) with (distance=l2, type=ivf_flat);
show create table t1_post;

--disable_warnings
drop table if exists t1_post;
--enable_warnings
create table t1_post(c1 int, c2 vector(10), primary key(c1)) PARTITION BY KEY(c1) partitions 16;
insert into t1_post values(1, '[0.203846,0.205289,0.880265,0.824340,0.615737,0.496899,0.983632,0.865571,0.248373,0.542833]');
insert into t1_post values(2, '[0.735541,0.670776,0.903237,0.447223,0.232028,0.659316,0.765661,0.226980,0.579658,0.933939]');
insert into t1_post values(3, '[0.327936,0.048756,0.084670,0.389642,0.970982,0.370915,0.181664,0.940780,0.013905,0.628127]');
create vector index idx1 on t1_post(c2) with (distance=l2, type=ivf_flat);
show create table t1_post;

# clear
--disable_warnings
drop table if exists t1_post;
--enable_warnings
# 多 rowkey
--disable_warnings
drop table if exists t1;
--enable_warnings

create table t1(c1 int, c2 varchar(100), c3 vector(3), primary key(c2, c1), vector index idxv(c3) with (distance=L2, type=hnsw, lib=vsag, m=20, ef_construction=200, ef_search=200, extra_info_max_size=512))
PARTITION BY RANGE (c1) (
PARTITION p0 VALUES LESS THAN (20),
PARTITION p1 VALUES LESS THAN (40),
PARTITION p2 VALUES LESS THAN (70),
PARTITION p3 VALUES LESS THAN (400),
PARTITION pMax VALUES LESS THAN MAXVALUE
);

create index idx1 on t1(c2);

insert into t1 values(1, 'GfHnmWjRTaIErsZ', '[0.203846,0.205289,0.880265]');
insert into t1 values(2, 'GfHnmWfrqesZ','[0.484526,0.669954,0.986755]');
insert into t1 values(3, 'GfHnmWntyeIErsZ','[0.327936,0.048756,0.084670]');
insert into t1 values(4, 'GfHnmWjeqTaIErsZ','[0.148869,0.878546,0.028024]');
insert into t1 values(5, 'GfHnmWjaIErsZ','[0.334970,0.857377,0.886132]');
insert into t1 values(6, 'GfHaIErsZ','[0.117582,0.302352,0.471198]');
insert into t1 values(7, 'GfHnmWjRxTaIErsZ','[0.551185,0.231134,0.075354]');
insert into t1 values(8, 'GfHnmErsZ','[0.185221,0.315131,0.558301]');
insert into t1 values(9, 'GfHnmWErsZ','[0.928764,0.254038,0.272721]');
insert into t1 values(10, 'GfHRxTaIErsZ','[0.345999,0.254102,0.950869]');
insert into t1 values(111, 'GfHnmTaIErsZ','[0.102417,0.769097,0.655852]');
insert into t1 values(212, 'GfHnmIErsZ','[0.260019,0.176781,0.252475]');
insert into t1 values(313, 'GfHnmaIErsZ','[0.727582,0.167779,0.383390]');
insert into t1 values(414, 'GfHnmaIErsZ','[0.440073,0.998299,0.178305]');
insert into t1 values(515, 'GfHErsZ','[0.593148,0.156687,0.351126]');
insert into t1 values(616, 'GfHnmWjRxTsZ','[0.995789,0.761186,0.830773]');
insert into t1 values(717, 'nmWjRxTsZ','[0.538628,0.082426,0.083695]');
insert into t1 values(818, 'HnmWjRxTaIErsZ','[0.515894,0.188949,0.420311]');
insert into t1 values(919, 'GfWjRxTaIErsZ','[0.329709,0.892973,0.850152]');
insert into t1 values(1030, 'GfHnjRxTaIErsZ','[0.055008,0.893954,0.445311]');

select * from t1 order by l2_distance(c3, [0.428146,0.408760,0.765300]) APPROXIMATE limit 10;

# 多 rowkey
--disable_warnings
drop table if exists t1;
--enable_warnings

create table t1(c1 int, c2 varchar(100), c3 vector(3), primary key(c2, c1))
PARTITION BY RANGE (c1) (
PARTITION p0 VALUES LESS THAN (20),
PARTITION p1 VALUES LESS THAN (40),
PARTITION p2 VALUES LESS THAN (70),
PARTITION p3 VALUES LESS THAN (400),
PARTITION pMax VALUES LESS THAN MAXVALUE
);

insert into t1 values(1, 'GfHnmWjRTaIErsZ', '[0.203846,0.205289,0.880265]');
insert into t1 values(2, 'GfHnmWfrqesZ','[0.484526,0.669954,0.986755]');
insert into t1 values(3, 'GfHnmWntyeIErsZ','[0.327936,0.048756,0.084670]');
insert into t1 values(4, 'GfHnmWjeqTaIErsZ','[0.148869,0.878546,0.028024]');
insert into t1 values(5, 'GfHnmWjaIErsZ','[0.334970,0.857377,0.886132]');
insert into t1 values(6, 'GfHaIErsZ','[0.117582,0.302352,0.471198]');
insert into t1 values(7, 'GfHnmWjRxTaIErsZ','[0.551185,0.231134,0.075354]');
insert into t1 values(8, 'GfHnmErsZ','[0.185221,0.315131,0.558301]');
insert into t1 values(9, 'GfHnmWErsZ','[0.928764,0.254038,0.272721]');
insert into t1 values(10, 'GfHRxTaIErsZ','[0.345999,0.254102,0.950869]');
insert into t1 values(111, 'GfHnmTaIErsZ','[0.102417,0.769097,0.655852]');
insert into t1 values(212, 'GfHnmIErsZ','[0.260019,0.176781,0.252475]');
insert into t1 values(313, 'GfHnmaIErsZ','[0.727582,0.167779,0.383390]');
insert into t1 values(414, 'GfHnmaIErsZ','[0.440073,0.998299,0.178305]');
insert into t1 values(515, 'GfHErsZ','[0.593148,0.156687,0.351126]');
insert into t1 values(616, 'GfHnmWjRxTsZ','[0.995789,0.761186,0.830773]');
insert into t1 values(717, 'nmWjRxTsZ','[0.538628,0.082426,0.083695]');
insert into t1 values(818, 'HnmWjRxTaIErsZ','[0.515894,0.188949,0.420311]');
insert into t1 values(919, 'GfWjRxTaIErsZ','[0.329709,0.892973,0.850152]');
insert into t1 values(1030, 'GfHnjRxTaIErsZ','[0.055008,0.893954,0.445311]');

create index idx1 on t1(c2);
create vector index idxv on t1(c3) with (distance=l2, type=hnsw, lib=vsag ,EXTRA_INFO_MAX_SIZE=512);

select * from t1 order by l2_distance(c3, [0.428146,0.408760,0.765300]) APPROXIMATE limit 10;


# 修复 2025051600109041243 多 rowkey
--disable_warnings
drop table if exists t1;
--enable_warnings

create table t1(c1 varchar(100), c2 varchar(100), c3 vector(3), primary key(c2, c1));

insert into t1 values('1', 'GfHnmWjRTaIErsZ', '[0.203846,0.205289,0.880265]');
insert into t1 values('2', 'GfHnmWfrqesZ','[0.484526,0.669954,0.986755]');
insert into t1 values('3', 'GfHnmWntyeIErsZ','[0.327936,0.048756,0.084670]');
insert into t1 values('4', 'GfHnmWjeqTaIErsZ','[0.148869,0.878546,0.028024]');
insert into t1 values('5', 'GfHnmWjaIErsZ','[0.334970,0.857377,0.886132]');
insert into t1 values('6', 'GfHaIErsZ','[0.117582,0.302352,0.471198]');
insert into t1 values('7', 'GfHnmWjRxTaIErsZ','[0.551185,0.231134,0.075354]');
insert into t1 values('8', 'GfHnmErsZ','[0.185221,0.315131,0.558301]');
insert into t1 values('9', 'GfHnmWErsZ','[0.928764,0.254038,0.272721]');
insert into t1 values('10', 'GfHRxTaIErsZ','[0.345999,0.254102,0.950869]');
insert into t1 values('111', 'GfHnmTaIErsZ','[0.102417,0.769097,0.655852]');
insert into t1 values('212', 'GfHnmIErsZ','[0.260019,0.176781,0.252475]');
insert into t1 values('313', 'GfHnmaIErsZ','[0.727582,0.167779,0.383390]');
insert into t1 values('414', 'GfHnmaIErsZ','[0.440073,0.998299,0.178305]');
insert into t1 values('515', 'GfHErsZ','[0.593148,0.156687,0.351126]');
insert into t1 values('616', 'GfHnmWjRxTsZ','[0.995789,0.761186,0.830773]');
insert into t1 values('717', 'nmWjRxTsZ','[0.538628,0.082426,0.083695]');
insert into t1 values('818', 'HnmWjRxTaIErsZ','[0.515894,0.188949,0.420311]');
insert into t1 values('919', 'GfWjRxTaIErsZ','[0.329709,0.892973,0.850152]');
insert into t1 values('1030', 'GfHnjRxTaIErsZ','[0.055008,0.893954,0.445311]');

create vector index idxv on t1(c3) with (distance=l2, type=hnsw, lib=vsag ,EXTRA_INFO_MAX_SIZE=512);

select * from t1 order by l2_distance(c3, [0.428146,0.408760,0.765300]) APPROXIMATE limit 1;
select * from t1 where c1 in ('111', '212') order by l2_distance(c3, [0.428146,0.408760,0.765300]) APPROXIMATE limit 1;
select * from t1 where c2 in ('GfHaIErsZ', 'GfHnmWErsZ', 'GfHnjRxTaIErsZ') order by l2_distance(c3, [0.428146,0.408760,0.765300]) APPROXIMATE limit 1;

--disable_warnings
drop table if exists t1;
--enable_warnings


# 先后建 再insert
--disable_warnings
drop table if exists t1;
--enable_warnings

create table t1(c1 int, c2 int, c3 vector(3), primary key(c2, c1))
PARTITION BY RANGE (c1) (
PARTITION p0 VALUES LESS THAN (20),
PARTITION p1 VALUES LESS THAN (40),
PARTITION p2 VALUES LESS THAN (70),
PARTITION p3 VALUES LESS THAN (400),
PARTITION pMax VALUES LESS THAN MAXVALUE
);

create index idx1 on t1(c2);

insert into t1 values(1, 90, '[0.203846,0.205289,0.880265]');
insert into t1 values(2, 98,'[0.484526,0.669954,0.986755]');
insert into t1 values(3, 80,'[0.327936,0.048756,0.084670]');
insert into t1 values(4, 75,'[0.148869,0.878546,0.028024]');
insert into t1 values(5, 8,'[0.334970,0.857377,0.886132]');
insert into t1 values(6, 9,'[0.117582,0.302352,0.471198]');
insert into t1 values(7, 19,'[0.551185,0.231134,0.075354]');
insert into t1 values(8, 39,'[0.185221,0.315131,0.558301]');
insert into t1 values(9, 58,'[0.928764,0.254038,0.272721]');
insert into t1 values(10, 62,'[0.345999,0.254102,0.950869]');
insert into t1 values(11, 35,'[0.102417,0.769097,0.655852]');
insert into t1 values(12, 41,'[0.260019,0.176781,0.252475]');
insert into t1 values(13, 36,'[0.727582,0.167779,0.383390]');
insert into t1 values(14, 1,'[0.440073,0.998299,0.178305]');
insert into t1 values(15, 92,'[0.593148,0.156687,0.351126]');
insert into t1 values(16, 53,'[0.995789,0.761186,0.830773]');
insert into t1 values(17, 45,'[0.538628,0.082426,0.083695]');
insert into t1 values(18, 7,'[0.515894,0.188949,0.420311]');
insert into t1 values(19, 23,'[0.329709,0.892973,0.850152]');
insert into t1 values(30, 74,'[0.055008,0.893954,0.445311]');

create vector index idxv on t1(c3) with (distance=L2, type=hnsw, lib=vsag, m=20, ef_construction=200, ef_search=200, extra_info_max_size=512);
select * from t1 order by l2_distance(c3, [0.428146,0.408760,0.765300]) APPROXIMATE limit 10;

insert into t1 values(31, 61,'[0.271288,0.969836,0.899836]');
insert into t1 values(32, 35,'[0.050261,0.845356,0.877143]');
insert into t1 values(33, 88,'[0.802323,0.671325,0.694353]');
insert into t1 values(34, 54,'[0.003465,0.902425,0.745576]');
insert into t1 values(35, 15,'[0.488643,0.217055,0.257016]');
insert into t1 values(36, 83,'[0.646577,0.103579,0.802476]');
insert into t1 values(37, 56,'[0.318426,0.707079,0.196895]');
insert into t1 values(38, 19,'[0.983855,0.265534,0.566591]');
insert into t1 values(39, 77,'[0.957104,0.729224,0.092537]');
insert into t1 values(50, 23,'[0.495983,0.556285,0.986712]');
insert into t1 values(51, 68,'[0.956373,0.549782,0.493153]');
insert into t1 values(52, 37,'[0.470215,0.788596,0.534499]');
insert into t1 values(53, 46,'[0.660493,0.373283,0.755029]');
insert into t1 values(54, 79,'[0.100299,0.676867,0.970798]');
insert into t1 values(55, 13,'[0.802192,0.079942,0.627571]');
insert into t1 values(56, 29,'[0.109255,0.865682,0.368419]');
insert into t1 values(57, 70,'[0.589309,0.026667,0.665149]');
insert into t1 values(58, 38,'[0.769838,0.006709,0.233108]');
insert into t1 values(59, 57,'[0.731215,0.949661,0.397933]');
insert into t1 values(70, 48,'[0.735541,0.670776,0.903237]');
insert into t1 values(71, 94,'[0.880265,0.824340,0.615737]');
insert into t1 values(72, 62,'[0.903237,0.447223,0.232028]');
insert into t1 values(73, 25,'[0.084670,0.389642,0.970982]');
insert into t1 values(74, 58,'[0.028024,0.326642,0.044912]');
insert into t1 values(75, 34,'[0.886132,0.668270,0.983913]');
insert into t1 values(76, 73,'[0.471198,0.248725,0.315868]');
insert into t1 values(77, 20,'[0.075354,0.230557,0.248149]');
insert into t1 values(78, 76,'[0.558301,0.543172,0.335010]');
insert into t1 values(79, 49,'[0.272721,0.648755,0.966464]');
insert into t1 values(90, 57,'[0.950869,0.275233,0.844568]');

select * from t1 order by l2_distance(c3, [0.428146,0.408760,0.765300]) APPROXIMATE limit 10;

# 先后建 再insert
--disable_warnings
drop table if exists t1;
--enable_warnings

create table t1(c1 int, c2 int, c3 vector(3), primary key(c2, c1))
PARTITION BY RANGE (c1) (
PARTITION p0 VALUES LESS THAN (20),
PARTITION p1 VALUES LESS THAN (40),
PARTITION p2 VALUES LESS THAN (70),
PARTITION p3 VALUES LESS THAN (400),
PARTITION pMax VALUES LESS THAN MAXVALUE
);

create index idx1 on t1(c2);

insert into t1 values(1, 90, '[0.203846,0.205289,0.880265]');
insert into t1 values(2, 98,'[0.484526,0.669954,0.986755]');
insert into t1 values(3, 80,'[0.327936,0.048756,0.084670]');
insert into t1 values(4, 75,'[0.148869,0.878546,0.028024]');
insert into t1 values(5, 8,'[0.334970,0.857377,0.886132]');
insert into t1 values(6, 9,'[0.117582,0.302352,0.471198]');
insert into t1 values(7, 19,'[0.551185,0.231134,0.075354]');
insert into t1 values(8, 39,'[0.185221,0.315131,0.558301]');
insert into t1 values(9, 58,'[0.928764,0.254038,0.272721]');
insert into t1 values(10, 62,'[0.345999,0.254102,0.950869]');
insert into t1 values(11, 35,'[0.102417,0.769097,0.655852]');
insert into t1 values(12, 41,'[0.260019,0.176781,0.252475]');
insert into t1 values(13, 36,'[0.727582,0.167779,0.383390]');
insert into t1 values(14, 1,'[0.440073,0.998299,0.178305]');
insert into t1 values(15, 92,'[0.593148,0.156687,0.351126]');
insert into t1 values(16, 53,'[0.995789,0.761186,0.830773]');
insert into t1 values(17, 45,'[0.538628,0.082426,0.083695]');
insert into t1 values(18, 7,'[0.515894,0.188949,0.420311]');
insert into t1 values(19, 23,'[0.329709,0.892973,0.850152]');
insert into t1 values(30, 74,'[0.055008,0.893954,0.445311]');

create vector index idxv on t1(c3) with (distance=L2, type=hnsw_sq, lib=vsag, m=20, ef_construction=200, ef_search=200, extra_info_max_size=512);
select * from t1 order by l2_distance(c3, [0.428146,0.408760,0.765300]) APPROXIMATE limit 10;

insert into t1 values(31, 61,'[0.271288,0.969836,0.899836]');
insert into t1 values(32, 35,'[0.050261,0.845356,0.877143]');
insert into t1 values(33, 88,'[0.802323,0.671325,0.694353]');
insert into t1 values(34, 54,'[0.003465,0.902425,0.745576]');
insert into t1 values(35, 15,'[0.488643,0.217055,0.257016]');
insert into t1 values(36, 83,'[0.646577,0.103579,0.802476]');
insert into t1 values(37, 56,'[0.318426,0.707079,0.196895]');
insert into t1 values(38, 19,'[0.983855,0.265534,0.566591]');
insert into t1 values(39, 77,'[0.957104,0.729224,0.092537]');
insert into t1 values(50, 23,'[0.495983,0.556285,0.986712]');
insert into t1 values(51, 68,'[0.956373,0.549782,0.493153]');
insert into t1 values(52, 37,'[0.470215,0.788596,0.534499]');
insert into t1 values(53, 46,'[0.660493,0.373283,0.755029]');
insert into t1 values(54, 79,'[0.100299,0.676867,0.970798]');
insert into t1 values(55, 13,'[0.802192,0.079942,0.627571]');
insert into t1 values(56, 29,'[0.109255,0.865682,0.368419]');
insert into t1 values(57, 70,'[0.589309,0.026667,0.665149]');
insert into t1 values(58, 38,'[0.769838,0.006709,0.233108]');
insert into t1 values(59, 57,'[0.731215,0.949661,0.397933]');
insert into t1 values(70, 48,'[0.735541,0.670776,0.903237]');
insert into t1 values(71, 94,'[0.880265,0.824340,0.615737]');
insert into t1 values(72, 62,'[0.903237,0.447223,0.232028]');
insert into t1 values(73, 25,'[0.084670,0.389642,0.970982]');
insert into t1 values(74, 58,'[0.028024,0.326642,0.044912]');
insert into t1 values(75, 34,'[0.886132,0.668270,0.983913]');
insert into t1 values(76, 73,'[0.471198,0.248725,0.315868]');
insert into t1 values(77, 20,'[0.075354,0.230557,0.248149]');
insert into t1 values(78, 76,'[0.558301,0.543172,0.335010]');
insert into t1 values(79, 49,'[0.272721,0.648755,0.966464]');
insert into t1 values(90, 57,'[0.950869,0.275233,0.844568]');

select * from t1 order by l2_distance(c3, [0.428146,0.408760,0.765300]) APPROXIMATE limit 10;

# 边界测试
## 正常
--disable_warnings
drop table if exists t1;
--enable_warnings
create table t1(c1 int, c2 vector(100), primary key(c1), vector index idx1(c2) with (distance=l2, type=hnsw, lib=vsag,EXTRA_INFO_MAX_SIZE=512));
show create table t1;

## rowkey 太大
--disable_warnings
drop table if exists t1;
--enable_warnings
--error 1210
create table t1(c1 varchar(100), c2 vector(100), primary key(c1), vector index idx1(c2) with (distance=l2, type=hnsw, lib=vsag,EXTRA_INFO_MAX_SIZE=90));

--disable_warnings
drop table if exists t1;
--enable_warnings
--error 1210
create table t1(c1 int, c2 vector(100), primary key(c1), vector index idx1(c2) with (distance=l2, type=hnsw, lib=vsag,EXTRA_INFO_MAX_SIZE=2));

## 不设置 extra_info_max，使用默认值
--disable_warnings
drop table if exists t1;
--enable_warnings
create table t1(c1 int, c2 vector(100), primary key(c1), vector index idx1(c2) with (distance=l2, type=hnsw, lib=vsag));
show create table t1;

# The retired session variable must be rejected; index-level options remain supported.
--error 1193
set ob_hnsw_extra_info_max_size = 2;
--disable_warnings
drop table if exists t1;
--enable_warnings
create table t1(c1 int, c2 vector(100), primary key(c1), vector index idx1(c2) with (distance=l2, type=hnsw, lib=vsag));
show create table t1;
--error 1193
set ob_hnsw_extra_info_max_size = 1024;

## 类型不支持
--disable_warnings
drop table if exists t1;
--enable_warnings
--error 1210
create table t1(c1 char(100), c2 vector(100), primary key(c1), vector index idx1(c2) with (distance=l2, type=hnsw, lib=vsag,EXTRA_INFO_MAX_SIZE=100));

--disable_warnings
drop table if exists t1;
--enable_warnings
create table t1(c1 char(100), c2 vector(100), primary key(c1), vector index idx1(c2) with (distance=l2, type=hnsw, lib=vsag));
show create table t1;

--disable_warnings
drop table if exists t1;
drop table if exists t1_post;
--enable_warnings

create table t1_post(c1 int, c2 vector(10), primary key(c1), vector index idx1(c2) with (distance=l2, type=hnsw, lib=vsag,EXTRA_INFO_MAX_SIZE=512));
insert into t1_post values(1, '[0.203846,0.205289,0.880265,0.824340,0.615737,0.496899,0.983632,0.865571,0.248373,0.542833]');
update t1_post set c1 = 10;

--disable_warnings
drop table if exists t1;
drop table if exists t1_post;
--enable_warnings

create table t1(c1 vector(3), c2 array(float), c3 int auto_increment, c4 timestamp, primary key(c3, c4), vector index idx_1(c1) with (distance=l2, type=hnsw, extra_info_max_size=1)) partition by range(unix_timestamp(c4)) (partition p0 values less than (unix_timestamp('2010-01-01')), partition p1 values less than(unix_timestamp('2020-01-01')));
insert into t1 values([1,1,1],[1,1,1],200,'2015-5-5');
insert into t1 values([1,1,1],[1,1,1],201,'2015-5-5');
UPDATE t1 SET c3 = 202 WHERE c3 = 201;

--disable_warnings
drop table if exists t1;
drop table if exists t1_post;
--enable_warnings
set ob_enable_index_direct_select = 1;
create table t1(c1 int, c2 int, c3 vector(3), primary key(c2, c1), vector index idxv(c3) with (distance=L2, type=hnsw, lib=vsag, m=20, ef_construction=200, ef_search=200, extra_info_max_size=512))
PARTITION BY RANGE (c1) (
PARTITION p0 VALUES LESS THAN (20),
PARTITION p1 VALUES LESS THAN (40),
PARTITION p2 VALUES LESS THAN (70),
PARTITION p3 VALUES LESS THAN (400),
PARTITION pMax VALUES LESS THAN MAXVALUE
);

insert into t1 values(1, 90, '[0.203846,0.205289,0.880265]');
insert into t1 values(2, 98,'[0.484526,0.669954,0.986755]');
insert into t1 values(3, 80,'[0.327936,0.048756,0.084670]');
insert into t1 values(4, 75,'[0.148869,0.878546,0.028024]');
insert into t1 values(5, 8,'[0.334970,0.857377,0.886132]');
insert into t1 values(6, 9,'[0.117582,0.302352,0.471198]');
insert into t1 values(7, 19,'[0.551185,0.231134,0.075354]');
insert into t1 values(8, 39,'[0.185221,0.315131,0.558301]');
insert into t1 values(9, 58,'[0.928764,0.254038,0.272721]');
insert into t1 values(10, 62,'[0.345999,0.254102,0.950869]');
insert into t1 values(11, 35,'[0.102417,0.769097,0.655852]');

let $table_id = `select table_id from oceanbase.__all_table where table_name = 't1' and database_id = (select database_id from oceanbase.__all_database where database_name = 'test');`;
let $delta_buf_table_idx = `select CONCAT('__idx_', $table_id , '_idxv') from dual;`;
--replace_regex /__idx_[0-9]*/__idx_DATA_TABLE_ID/g
eval select c1, c2 from $delta_buf_table_idx;

--disable_warnings
drop table if exists t1;
drop table if exists t1_post;
--enable_warnings
# 2025051200108923003, 验证修复 offline ddl 主键后写入失败
create table t1_post(c0 tinyint primary key, c1 int not null, c3 int, c4 int, c2 vector(10));  
create vector index idx1 on t1_post(c2) with (distance=l2, type=hnsw_sq, lib=vsag,EXTRA_INFO_MAX_SIZE=1);
show create table t1_post;
insert into t1_post values(0, 1, 200, 200, '[0.203846,0.205289,0.880265,0.824340,0.615737,0.496899,0.983632,0.865571,0.248373,0.542833]');
alter /*+ PARALLEL(1) */ table t1_post modify c0 int;
show create table t1_post;
insert into t1_post values(1, 2, 300, 300, '[0.403846,0.505289,0.680265,0.7824340,0.615737,0.496899,0.983632,0.865571,0.248373,0.542833]');

# 2500100242377, 修复 vsag 对不存在的vid不返回 -1
--disable_warnings
drop table if exists t1;
--enable_warnings
create table t1(c1 varchar(10), c2 vector(3), c3 sparsevector,primary key(c1),vector index idx2(c2) with (distance=l2, type=hnsw, EXTRA_INFO_MAX_SIZE=1));
insert into t1 values(1, '[0.203846,0.205289,0.880265]','{1:1.5, 3:3.6}');
insert into t1 values(2, '[0.226980,0.579658,0.933939]','{2:1.5, 3:3.6}');
insert into t1 values(3, '[0.181664,0.013905,0.628127]','{3:1.5, 3:3.6}');
insert into t1 values(4, '[0.442633,0.637534,0.633993]','{4:1.5, 3:3.6}');
insert into t1 values(5, '[0.190118,0.959676,0.796483]','{5:1.5, 3:3.6}');
insert into t1 values(6, '[0.710370,0.007130,0.710913]','{6:1.5, 3:3.6}');
insert into t1 values(7, '[0.238120,0.289662,0.970101]','{7:1.5, 3:3.6}');
insert into t1 values(8, '[0.168794,0.567442,0.062338]','{8:1.5, 3:3.6}');
insert into t1 values(9, '[0.901419,0.676738,0.122339]','{9:1.5, 3:3.6}');
insert into t1 values(10, null,null);
select  * from t1 where c3 is null order by l2_distance(c2, [0.712338,0.603321,0.133444]) APPROXIMATE limit 100;

--disable_warnings
drop table if exists t1;
--enable_warnings
create table t1(c1 varchar(20), c2 vector(50), c3  vector(3) ,c4 vector(50) as (c2),c5 int, primary key(c1));

insert into t1(c1,c2,c3, c5) values('1', array_range(1,51),'[0.203846,0.205289,0.880265]', 10);
insert into t1(c1,c2,c3, c5) values('2', array_range(2,52),'[0.203846,0.205289,0.880265]', 10);
insert into t1(c1,c2,c3, c5) values('3', array_range(3,53),'[0.203846,0.205289,0.880265]', 10);
insert into t1(c1,c2,c3, c5) values('4', array_range(4,54),'[0.203846,0.205289,0.880265]', 10);
insert into t1(c1,c2,c3, c5) values('5', array_range(10001,10051),'[0.203846,0.205289,0.880265]', 10);

create vector index idx2 on t1(c2) with (distance=l2, type=hnsw, EXTRA_INFO_MAX_SIZE=100);

select  * from t1 where c5=10 order by l2_distance(c2, array_range(100,150)) APPROXIMATE limit 100;

insert into t1(c1,c2,c3, c5) values('6', array_range(100,150),'[0.203846,0.205289,0.880265]', 10);
insert into t1(c1,c2,c3, c5) values('7', array_range(200,250),'[0.203846,0.205289,0.880265]', 10);
insert into t1(c1,c2,c3, c5) values('8', array_range(1000,1050),'[0.203846,0.205289,0.880265]', 10);
insert into t1(c1,c2,c3, c5) values('100000000', array_range(10000,10050),'[0.203846,0.205289,0.880265]', 10);
insert into t1(c1,c2,c3, c5) values('10', array_range(10000,10050),'[0.203846,0.205289,0.880265]', 10);

select  * from t1 where c5=10 order by l2_distance(c2, array_range(100,150)) APPROXIMATE limit 100;

--disable_warnings
drop table if exists t1;
drop table if exists t1_post;
--enable_warnings
# 测试 extra_info 不支持的类型，后建索引
create table t1(c1 int, c2 char(200) , c3 vector(3), primary key(c1, c2));
insert into t1 values (1, 'aa', '[1,1,1]');
create vector index idx1 on t1(c3) with (distance=l2, type=hnsw_bq );

--disable_warnings
drop table if exists t1;
drop table if exists t1_post;
--enable_warnings
# 测试 ALTER TABLE  MODIFY 列精度
create table t1(c1 varchar(10), c2 vector(50), c3  vector(3) ,c4 vector(50) as (c2),primary key(c1),vector index idx2(c2) with (distance=l2, type=hnsw, EXTRA_INFO_MAX_SIZE=20));
insert into t1(c1,c2,c3) values(10, array_range(1,51),'[0.203846,0.205289,0.880265]');
ALTER TABLE t1 MODIFY c1 varchar(9);
insert into t1(c1,c2,c3) values(14, array_range(10001,10051),'[0.203846,0.205289,0.880265]');
--error 1210
ALTER TABLE t1 MODIFY c1 varchar(21);
ALTER TABLE t1 MODIFY c1 varchar(20);
insert into t1(c1,c2,c3) values(11, array_range(10001,10051),'[0.203846,0.205289,0.880265]');
select  * from t1 where c3 is not null order by l2_distance(c2, array_range(100,150)) APPROXIMATE limit 100;

--disable_warnings
drop table if exists t1;
--enable_warnings
create table t1(c1 varchar(10), c2 vector(50), c3  vector(3) ,c4 vector(50) as (c2),primary key(c1),vector index idx2(c2) with (distance=l2, type=hnsw));
insert into t1(c1,c2,c3) values(10, array_range(1,51),'[0.203846,0.205289,0.880265]');
ALTER TABLE t1 MODIFY c1 varchar(9);
insert into t1(c1,c2,c3) values(14, array_range(10001,10051),'[0.203846,0.205289,0.880265]');
ALTER TABLE t1 MODIFY c1 varchar(21);
ALTER TABLE t1 MODIFY c1 varchar(20);
insert into t1(c1,c2,c3) values(11, array_range(10001,10051),'[0.203846,0.205289,0.880265]');
select  * from t1 where c3 is not null order by l2_distance(c2, array_range(100,150)) APPROXIMATE limit 100;

--disable_warnings
drop table if exists t1;
drop table if exists t1_post;
--enable_warnings
