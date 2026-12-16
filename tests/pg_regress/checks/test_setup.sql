SELECT count(*) = 1000 AND min(unique1) = 0 AND max(unique1) = 999 FROM onek;
SELECT count(*) = 10000 AND min(unique1) = 0 AND max(unique1) = 9999 FROM tenk1;
SELECT count(*) = 3 FROM stud_emp;
SELECT count(*) = 2 FROM pg_inherits
WHERE inhrelid = 'stud_emp'::regclass AND inhparent IN ('emp'::regclass, 'student'::regclass);
