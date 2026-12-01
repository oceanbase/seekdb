select
    digest, seq, match (detail) against ("scientist") as relevance
from
    t_ir_single_column
where
    match (detail) against ("scientist") and seq >= 4;

select
    digest, seq, match (detail) against ("scientist") as relevance
from
    t_ir_single_column
where
    match (detail) against ("scientist") and digest = "Ken Thompson";

select
    digest, seq, match (detail) against ("scientist") as relevance
from
    t_ir_single_column
where
    match (detail) against ("scientist") and digest = "Yann LeCun";

explain
select
    digest, seq, match (detail) against ("scientist") as relevance
from
    t_ir_single_column
where
    match (detail) against ("scientist") and digest like "%Ken%";

select
    digest, seq, match (detail) against ("scientist") as relevance
from
    t_ir_single_column
where
    match (detail) against ("scientist") and digest like "%Ken%";

select
    digest, seq, match (detail) against ("scientist") as relevance
from
    t_ir_single_column
where
    match (detail) against ("scientist") and digest like "%LeCun%";

select
    digest, match (detail) against ("distributed database") as relevance
from
    t_ir_single_column
where
    match (detail) against ("distributed database")
order by
    relevance desc;

select
    digest, match (detail) against ("relational database") as relevance
from
    t_ir_single_column
where
    match (detail) against ("relational database")
order by
    relevance desc;

select
    digest, match (detail) against ("relational distributed database") as relevance
from
    t_ir_single_column
where
    match (detail) against ("relational distributed database")
order by
    relevance desc;

select
    digest, match (detail) against ("distributed relational database") as relevance
from
    t_ir_single_column
where
    match (detail) against ("distributed relational database")
order by
    relevance desc;
