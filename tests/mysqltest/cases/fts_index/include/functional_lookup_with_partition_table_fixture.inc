--disable_query_log
let $ci_saved__enable_index_merge = query_get_value(select value from oceanbase.__all_virtual_sys_parameter_stat where name='_enable_index_merge', value, 1);
let $ci_saved__rowsets_max_rows = query_get_value(select value from oceanbase.__all_virtual_sys_parameter_stat where name='_rowsets_max_rows', value, 1);
--enable_query_log
# owner: saitong.zst
# owner group: storage
# description: text retrieval query with functional lookup

--disable_warnings
drop database if exists fts;
create database fts;
use fts;
--enable_warnings

create table t_ir_single_column(
  digest varchar(512),
  detail varchar(4096),
  seq int,
  fulltext index i1(detail),
  fulltext index i2(digest, detail),
  index i3(seq)) partition by range(seq) (
    PARTITION p0 VALUES LESS THAN (6),
    PARTITION p1 VALUES LESS THAN (9),
    PARTITION p2 VALUES LESS THAN (1000),
    PARTITION p3 VALUES LESS THAN (MAXVALUE)
  );

create table t_dim(
  seq int,
  dim_info varchar(512),
  index i1(seq));

--result_format 4

insert into t_ir_single_column (digest, detail, seq) values
    ("Gerard Salton", "Gerard A. Gerry Salton (8 March 1927 – 28 August 1995) was a professor of Computer Science at Cornell University. Salton was perhaps the leading computer scientist working in the field of information retrieval during his time, and the father of Information Retrieval", 0),
    ("Edgar F. Codd", "Edgar Frank Ted Codd (19 August 1923 – 18 April 2003) was an English computer scientist who, while working for IBM, invented the relational model for database management, the theoretical basis for relational databases and relational database management systems. ", 1),
    ("Michael Stonebraker", "Michael Ralph Stonebraker (born October 11, 1943[6]) is a computer scientist specializing in database systems. Through a series of academic prototypes and commercial startups, Stonebraker's research and products are central to many relational databases. ", 2),
    ("Geoffrey Hinton", "Geoffrey Everest Hinton CC FRS FRSC (born 6 December 1947) is a British-Canadian computer scientist and cognitive psychologist, most noted for his work on artificial neural networks.", 3),
    ("Yann LeCun", "Yann André LeCun[1] (born 8 July 1960) is a Turing Award winning French computer scientist working primarily in the fields of machine learning, computer vision, mobile robotics and computational neuroscience.", 4),
    ("Ken Thompson", "Kenneth Lane Thompson (born February 4, 1943) is an American pioneer of computer science. Thompson worked at Bell Labs for most of his career where he designed and implemented the original Unix operating system. ", 5),
    ("Gordon Plotkin", "Gordon David Plotkin, FRS FRSE MAE (born 9 September 1946) is a theoretical computer scientist in the School of Informatics at the University of Edinburgh. Plotkin is probably best known for his introduction of structural operational semantics (SOS) and his work on denotational semantics.", 6),
    ("Leslie Lamport", "Leslie B. Lamport (born February 7, 1941) is an American computer scientist and mathematician. Lamport is best known for his seminal work in distributed systems, and as the initial developer of the document preparation system LaTeX", 7);

insert into t_dim (seq, dim_info) values
    (1, "dim imfo 1"),
    (3, "dim imfo 3"),
    (4, "dim imfo 4"),
    (7, "dim imfo 7");
