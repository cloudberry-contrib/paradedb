-- The CBDB planner hook rejects plans that evaluate `@@@` on rows a Motion has moved away from
-- the segment holding their index entries (such a lookup silently misses).  Everything else,
-- including queries that don't use pg_search at all, must be left alone.

DROP TABLE IF EXISTS mc_plain, mc_plain2, mc_ctas, mc_authors, mc_books CASCADE;

-- queries without pg_search that need Redistribute/Broadcast motions
CREATE TABLE mc_plain (a int, b int) DISTRIBUTED BY (a);
CREATE TABLE mc_plain2 (a int, b int) DISTRIBUTED BY (a);
INSERT INTO mc_plain SELECT i, i % 5 FROM generate_series(1, 100) i;
INSERT INTO mc_plain2 SELECT * FROM mc_plain;
SELECT b, count(*) FROM mc_plain GROUP BY b ORDER BY b;
SELECT count(*) FROM mc_plain JOIN mc_plain2 ON mc_plain.b = mc_plain2.a;
SELECT count(DISTINCT b) FROM mc_plain;
SELECT count(*) FROM mc_plain WHERE b IN (SELECT b FROM mc_plain2 WHERE a > 50);
CREATE TABLE mc_ctas AS SELECT * FROM mc_plain DISTRIBUTED BY (b);
SELECT count(*) FROM mc_ctas;

-- 100 books, every other one about technology; books are joined on a column other than
-- their distribution key, so the join has to move them
CREATE TABLE mc_authors (id int, bio text) DISTRIBUTED BY (id);
CREATE TABLE mc_books (id int, author_id int, content text) DISTRIBUTED BY (id);
INSERT INTO mc_authors SELECT i, 'plain author' FROM generate_series(1, 100) i;
INSERT INTO mc_books SELECT i, (i * 7) % 100 + 1,
    CASE WHEN i % 2 = 0 THEN 'technology book' ELSE 'other book' END
FROM generate_series(1, 100) i;
CREATE INDEX mc_authors_idx ON mc_authors USING bm25 (id, bio) WITH (key_field = 'id');
CREATE INDEX mc_books_idx ON mc_books USING bm25 (id, content) WITH (key_field = 'id');
ANALYZE mc_authors;
ANALYZE mc_books;

-- searching first and moving rows afterwards is fine
SELECT content, count(*) FROM mc_books WHERE content @@@ 'technology' GROUP BY content;
SELECT count(DISTINCT author_id) FROM mc_books WHERE content @@@ 'technology';
SELECT count(*) FROM mc_authors a JOIN mc_books b ON a.id = b.author_id
WHERE b.content @@@ 'technology';

-- a cross-table OR is fine as long as neither side had to move
SELECT count(*) FROM mc_authors a JOIN mc_books b ON a.id = b.id
WHERE (a.bio @@@ 'science' OR b.content @@@ 'technology');

-- the cross-table OR becomes a join filter above the Redistribute Motion of mc_books
SELECT count(*) FROM mc_authors a JOIN mc_books b ON a.id = b.author_id
WHERE (a.bio @@@ 'science' OR b.content @@@ 'technology');

-- a plain EXPLAIN doesn't run the plan, so it may show it; EXPLAIN ANALYZE does run it
EXPLAIN (COSTS OFF) SELECT count(*) FROM mc_authors a JOIN mc_books b ON a.id = b.author_id
WHERE (a.bio @@@ 'science' OR b.content @@@ 'technology');
EXPLAIN (ANALYZE, COSTS OFF, TIMING OFF, SUMMARY OFF)
SELECT count(*) FROM mc_authors a JOIN mc_books b ON a.id = b.author_id
WHERE (a.bio @@@ 'science' OR b.content @@@ 'technology');

-- the filter can't be pushed below the LIMIT, so it would run on the coordinator after the Gather
SELECT count(*) FROM (SELECT * FROM mc_books ORDER BY id LIMIT 10) s
WHERE s.content @@@ 'technology';

-- the same inside an InitPlan
SELECT (SELECT count(*) FROM mc_authors a JOIN mc_books b ON a.id = b.author_id
        WHERE (a.bio @@@ 'science' OR b.content @@@ 'technology'));

-- inside a correlated SubPlan, above the Broadcast Motion of mc_authors
SELECT count(*) FROM mc_books b
WHERE (SELECT count(*) FROM mc_authors a
       WHERE a.id = b.author_id AND (a.bio @@@ 'science' OR b.content @@@ 'technology')) > 0;

-- the key reaches the SubPlan as a parameter, taken from rows that were gathered first
SELECT count(*) FROM (SELECT * FROM mc_books ORDER BY id LIMIT 100) s
WHERE EXISTS (SELECT 1 FROM mc_authors a WHERE a.id = 1
              AND s.id @@@ paradedb.with_index('mc_books_idx', paradedb.parse('content:technology'))
              OFFSET 0);

-- DML is checked too: moving rows into the target table after the search is fine...
CREATE TABLE mc_target (id int, author_id int) DISTRIBUTED BY (author_id);
INSERT INTO mc_target SELECT id, author_id FROM mc_books WHERE content @@@ 'technology';
SELECT count(*) FROM mc_target;
UPDATE mc_books SET author_id = author_id WHERE content @@@ 'technology';
DELETE FROM mc_target WHERE id IN (SELECT id FROM mc_books WHERE content @@@ 'technology');
SELECT count(*) FROM mc_target;

-- ...but searching rows that have already moved is not
INSERT INTO mc_target SELECT b.id, b.author_id FROM mc_authors a JOIN mc_books b ON a.id = b.author_id
WHERE (a.bio @@@ 'science' OR b.content @@@ 'technology');

-- searches in subqueries that move rows only afterwards are fine
SELECT (SELECT count(*) FROM mc_books WHERE content @@@ 'technology');
SELECT count(*) FROM mc_plain WHERE a IN (SELECT id FROM mc_books WHERE content @@@ 'technology');

DROP TABLE mc_plain, mc_plain2, mc_ctas, mc_authors, mc_books, mc_target CASCADE;
