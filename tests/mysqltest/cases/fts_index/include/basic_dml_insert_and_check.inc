SHOW CREATE TABLE fts_basic_dml_articles;

SHOW INDEX FROM fts_basic_dml_articles;

let $data_table_id = query_get_value(SELECT table_id FROM oceanbase.__all_table WHERE table_name = 'fts_basic_dml_articles' AND database_id = $database_id, table_id, 1);

let $rowkey_doc_table_name = query_get_value(SELECT table_name FROM oceanbase.__all_table WHERE index_type = 11 AND data_table_id = $data_table_id, table_name, 1);

let $doc_rowkey_table_name = query_get_value(SELECT table_name FROM oceanbase.__all_table WHERE index_type = 12 AND data_table_id = $data_table_id, table_name, 1);

let $fts_index_table_name = query_get_value(SELECT table_name FROM oceanbase.__all_table WHERE index_type = 13 AND data_table_id = $data_table_id, table_name, 1);

let $doc_word_table_name = query_get_value(SELECT table_name FROM oceanbase.__all_table WHERE index_type = 14 AND data_table_id = $data_table_id, table_name, 1);

let $__doc_id = query_get_value(SELECT column_name FROM oceanbase.__all_column WHERE table_id = $data_table_id and column_name like '__doc_id_%', column_name, 1);

let $__word_segment_16_17 = query_get_value(SELECT column_name FROM oceanbase.__all_column WHERE table_id = $data_table_id and column_name like '__word_segment_%', column_name, 1);

let $__word_count_16_17 = query_get_value(SELECT column_name FROM oceanbase.__all_column WHERE table_id = $data_table_id and column_name like '__word_count_%', column_name, 1);

let $__doc_length_16_17 = query_get_value(SELECT column_name FROM oceanbase.__all_column WHERE table_id = $data_table_id and column_name like '__doc_length_%', column_name, 1);


--echo ======================== insert ==========================

--enable_query_log

INSERT INTO fts_basic_dml_articles (title, content) VALUES
('OceanBase Tutorial', 'This is a tutorial about Oceanbase Fulltext.'),
('Fulltext Index', 'Fulltext index can be very useful.'),
('OceanBase Test Case', 'Writing test cases helps ensure quality.');

select * from fts_basic_dml_articles order by title;

--disable_query_log

set ob_enable_index_direct_select = 'ON';

eval select title, HEX(SUBSTRING($__doc_id, 9, 8)) as doc_id from $rowkey_doc_table_name;

eval select HEX(SUBSTRING($__doc_id, 9, 8)) as doc_id, title from $doc_rowkey_table_name;

eval select $__word_segment_16_17 as word, HEX(SUBSTRING($__doc_id, 9, 8)) as doc_id, $__word_count_16_17 as word_count, $__doc_length_16_17 as doc_length from $fts_index_table_name;

eval select HEX(SUBSTRING($__doc_id, 9, 8)) as doc_id, $__word_segment_16_17 as word, $__word_count_16_17 as word_count, $__doc_length_16_17 as doc_lenght from $doc_word_table_name;

--enable_query_log

INSERT INTO fts_basic_dml_articles (title, content) VALUES
('Optimizing OceanBase', 'This is a query optimization guide for OceanBase Database.'),
('How to use Database', 'This is a using tutorial about Databases.');

select * from fts_basic_dml_articles order by title;

--disable_query_log

eval select title, HEX(SUBSTRING($__doc_id, 9, 8)) as doc_id from $rowkey_doc_table_name;

eval select HEX(SUBSTRING($__doc_id, 9, 8)) as doc_id, title from $doc_rowkey_table_name;

eval select $__word_segment_16_17 as word, HEX(SUBSTRING($__doc_id, 9, 8)) as doc_id, $__word_count_16_17 as word_count, $__doc_length_16_17 as doc_length from $fts_index_table_name;

eval select HEX(SUBSTRING($__doc_id, 9, 8)) as doc_id, $__word_segment_16_17 as word, $__word_count_16_17 as word_count, $__doc_length_16_17 as doc_lenght from $doc_word_table_name;

--echo ========================= update ==========================

--enable_query_log

UPDATE fts_basic_dml_articles SET title = 'Fulltext Indexing' WHERE title = 'Fulltext Index';

select * from fts_basic_dml_articles order by title;

--disable_query_log

eval select title, HEX(SUBSTRING($__doc_id, 9, 8)) as doc_id from $rowkey_doc_table_name;

eval select HEX(SUBSTRING($__doc_id, 9, 8)) as doc_id, title from $doc_rowkey_table_name;

eval select $__word_segment_16_17 as word, HEX(SUBSTRING($__doc_id, 9, 8)) as doc_id, $__word_count_16_17 as word_count, $__doc_length_16_17 as doc_length from $fts_index_table_name;

eval select HEX(SUBSTRING($__doc_id, 9, 8)) as doc_id, $__word_segment_16_17 as word, $__word_count_16_17 as word_count, $__doc_length_16_17 as doc_lenght from $doc_word_table_name;

--echo ========================= delete ==========================

--enable_query_log

DELETE FROM fts_basic_dml_articles WHERE title = 'Optimizing OceanBase';

select * from fts_basic_dml_articles order by title;

--disable_query_log

eval select title, HEX(SUBSTRING($__doc_id, 9, 8)) as doc_id from $rowkey_doc_table_name;

eval select HEX(SUBSTRING($__doc_id, 9, 8)) as doc_id, title from $doc_rowkey_table_name;

eval select $__word_segment_16_17 as word, HEX(SUBSTRING($__doc_id, 9, 8)) as doc_id, $__word_count_16_17 as word_count, $__doc_length_16_17 as doc_length from $fts_index_table_name;

eval select HEX(SUBSTRING($__doc_id, 9, 8)) as doc_id, $__word_segment_16_17 as word, $__word_count_16_17 as word_count, $__doc_length_16_17 as doc_lenght from $doc_word_table_name;

--echo ========================== drop ===========================

--enable_query_log

DROP TABLE fts_basic_dml_articles;
