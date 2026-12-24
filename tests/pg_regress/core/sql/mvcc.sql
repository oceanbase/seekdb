-- Rows inserted by aborted subtransactions must stay invisible to
-- subsequent index reads in the same transaction.
BEGIN;

SET LOCAL enable_seqscan = false;
SET LOCAL enable_indexonlyscan = false;
SET LOCAL enable_bitmapscan = false;

CREATE TABLE clean_aborted_self(key int, data text);
CREATE INDEX clean_aborted_self_key ON clean_aborted_self(key);
INSERT INTO clean_aborted_self (key, data) VALUES (-1, 'visible');

DO $$
BEGIN
    FOR i IN 1..100 LOOP
        BEGIN
	    -- Check the full range inserted by the previous iteration.
            IF EXISTS(SELECT * FROM clean_aborted_self WHERE key BETWEEN 1 AND 100) THEN
	        RAISE data_corrupted USING MESSAGE = 'these rows should not exist';
            END IF;
            INSERT INTO clean_aborted_self SELECT g.i, 'rolling back in a sec' FROM generate_series(1, 100) g(i);
	    -- just some error that's not normally thrown
	    RAISE reading_sql_data_not_permitted USING MESSAGE = 'round and round again';
	EXCEPTION WHEN reading_sql_data_not_permitted THEN END;
    END LOOP;
END;$$;

-- Include the last aborted batch, then reuse a rolled-back key.
SELECT count(*) FROM clean_aborted_self WHERE key BETWEEN 1 AND 100;
INSERT INTO clean_aborted_self VALUES (100, 'reused');
SELECT * FROM clean_aborted_self WHERE key IN (-1, 100) ORDER BY key;

ROLLBACK;
