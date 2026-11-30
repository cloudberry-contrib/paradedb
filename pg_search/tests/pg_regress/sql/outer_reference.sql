-- `@@@` on a column of the outer query inside a correlated subquery must use the outer table's
-- index.  It used to be resolved against the subquery's range table, binding it to whichever
-- table sat at the same position there (cloudberry-contrib/paradedb#6).

DROP TABLE IF EXISTS or_authors, or_books, or_reviews, or_plain CASCADE;

CREATE TABLE or_authors (id int, bio text) DISTRIBUTED BY (id);
CREATE TABLE or_books (id int, author_id int, content text) DISTRIBUTED BY (id);
CREATE TABLE or_reviews (id int, content text) DISTRIBUTED BY (id);
CREATE TABLE or_plain (id int, note text) DISTRIBUTED BY (id);
INSERT INTO or_authors SELECT i, 'plain author' FROM generate_series(1, 10) i;
INSERT INTO or_books SELECT i, i,
    CASE WHEN i % 2 = 0 THEN 'technology book' ELSE 'other book' END
FROM generate_series(1, 10) i;
INSERT INTO or_reviews SELECT i, 'a review' FROM generate_series(1, 10) i;
INSERT INTO or_plain SELECT i, 'x' FROM generate_series(1, 10) i;
CREATE INDEX or_authors_idx ON or_authors USING bm25 (id, bio) WITH (key_field = 'id');
CREATE INDEX or_books_idx ON or_books USING bm25 (id, author_id, content) WITH (key_field = 'id');
CREATE INDEX or_reviews_idx ON or_reviews USING bm25 (id, content) WITH (key_field = 'id');

SELECT count(*) FROM or_books WHERE content @@@ 'technology';

-- the subquery's table has an index with the same field: used to return 0
SELECT count(*) FROM or_books b
WHERE (SELECT count(*) FROM or_reviews r
       WHERE r.id = b.id AND b.id @@@ paradedb.parse('content:technology')) > 0;

-- the subquery's table has no such field: used to fail to parse the query
SELECT count(*) FROM or_books b
WHERE (SELECT count(*) FROM or_authors a
       WHERE a.id = b.author_id AND b.content @@@ 'technology') > 0;

-- the subquery's table has no bm25 index at all: used to fail
SELECT count(*) FROM or_books b
WHERE (SELECT count(*) FROM or_plain p
       WHERE p.id = b.author_id AND b.content @@@ 'technology') > 0;

SELECT count(*) FROM or_books b
WHERE EXISTS (SELECT 1 FROM or_reviews r WHERE r.id = b.id AND b.content @@@ 'technology');

-- conditions on both the inner and the outer table
SELECT count(*) FROM or_books b
WHERE (SELECT count(*) FROM or_reviews r
       WHERE r.id = b.id AND r.content @@@ 'review' AND b.content @@@ 'technology') > 0;
SELECT count(*) FROM or_books b
WHERE (SELECT count(*) FROM or_reviews r
       WHERE r.id = b.id AND r.content @@@ 'nothing' AND b.content @@@ 'technology') > 0;

DROP TABLE or_authors, or_books, or_reviews, or_plain CASCADE;
