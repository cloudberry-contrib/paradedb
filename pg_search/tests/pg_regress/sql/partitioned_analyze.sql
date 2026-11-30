-- @@@ against a partitioned BM25 index must keep working after ANALYZE.
--
-- ANALYZE makes reltuples positive, which enables selectivity estimation.  On CBDB that is
-- dispatched to every segment, and a segment whose shard of a leaf index holds no documents
-- used to fail with "estimate_docs(): expected an index with only one segment".

DROP TABLE IF EXISTS pa_heap, pa_ao, pa_aocs CASCADE;

CREATE TABLE pa_heap (
    id SERIAL,
    description TEXT,
    rating INTEGER,
    category TEXT,
    price NUMERIC,
    availability_date date
) DISTRIBUTED BY (id)
PARTITION BY RANGE(availability_date) (
    PARTITION p201507 START ('2015-07-01'::date) END ('2015-08-01'::date),
    PARTITION p201508 START ('2015-08-01'::date) END ('2015-09-01'::date),
    DEFAULT PARTITION pothers
);
CREATE TABLE pa_ao (LIKE pa_heap)
WITH (appendonly='true', compresstype=zstd, compresslevel='7') DISTRIBUTED BY (id)
PARTITION BY RANGE(availability_date) (
    PARTITION p201507 START ('2015-07-01'::date) END ('2015-08-01'::date),
    PARTITION p201508 START ('2015-08-01'::date) END ('2015-09-01'::date),
    DEFAULT PARTITION pothers
);
CREATE TABLE pa_aocs (LIKE pa_heap)
WITH (appendonly='true', orientation='column') DISTRIBUTED BY (id)
PARTITION BY RANGE(availability_date) (
    PARTITION p201507 START ('2015-07-01'::date) END ('2015-08-01'::date),
    PARTITION p201508 START ('2015-08-01'::date) END ('2015-09-01'::date),
    DEFAULT PARTITION pothers
);

INSERT INTO pa_heap (id, description, rating, category, price, availability_date) VALUES
(1, 'Laptop with fast processor',  5, 'Electronics', 999.99,  '2015-07-01'),
(2, 'Gaming laptop with RGB',      5, 'Electronics', 1299.99, '2015-07-31'),
(3, 'Toy laptop for kids',         3, 'Toys',        499.99,  '2015-08-01'),
(4, 'Wireless keyboard and mouse', 4, 'Electronics', 79.99,   '2015-08-31'),
(5, 'Mechanical keyboard RGB',     5, 'Electronics', 149.99,  '2015-08-11'),
(6, 'Running shoes for athletes',  5, 'Sports',      89.99,   '2015-08-21'),
(7, 'Winter jacket warm',          4, 'Clothing',    129.99,  '2015-07-11'),
(8, 'Summer jacket light',         3, 'Clothing',    59.99,   '2015-08-21');
INSERT INTO pa_ao SELECT * FROM pa_heap;
INSERT INTO pa_aocs SELECT * FROM pa_heap;

CREATE INDEX pa_heap_idx ON pa_heap USING bm25 (id, description, rating, category, price)
WITH (key_field='id', text_fields='{"description": {}, "category": {"fast": true}}',
      numeric_fields='{"rating": {"fast": true}, "price": {"fast": true}}');
CREATE INDEX pa_ao_idx ON pa_ao USING bm25 (id, description, rating, category, price)
WITH (key_field='id', text_fields='{"description": {}, "category": {"fast": true}}',
      numeric_fields='{"rating": {"fast": true}, "price": {"fast": true}}');
CREATE INDEX pa_aocs_idx ON pa_aocs USING bm25 (id, description, rating, category, price)
WITH (key_field='id', text_fields='{"description": {}, "category": {"fast": true}}',
      numeric_fields='{"rating": {"fast": true}, "price": {"fast": true}}');

-- before ANALYZE
SELECT id, description FROM pa_heap WHERE description @@@ 'laptop' ORDER BY id;

ANALYZE pa_heap;
ANALYZE pa_ao;
ANALYZE pa_aocs;

-- parent tables
SELECT id, description FROM pa_heap WHERE description @@@ 'laptop' ORDER BY id;
SELECT id, description FROM pa_ao WHERE description @@@ 'laptop' ORDER BY id;
SELECT id, description FROM pa_aocs WHERE description @@@ 'laptop' ORDER BY id;
SELECT id, description FROM pa_ao WHERE description @@@ 'keyboard' OR category @@@ 'Clothing' ORDER BY id;

-- leaf partitions directly
SELECT id, description FROM pa_heap_1_prt_p201507 WHERE description @@@ 'laptop' ORDER BY id;
SELECT id, description FROM pa_ao_1_prt_p201508 WHERE description @@@ 'keyboard' ORDER BY id;
SELECT id, description FROM pa_aocs_1_prt_pothers WHERE description @@@ 'laptop' ORDER BY id;

-- per-segment estimates: a partitioned index has no storage, so it contributes nothing,
-- while the leaf index estimates add up to the number of matches
-- (OFFSET 0 keeps the call on the segments; on the coordinator it always returns 0)
SELECT sum(e) FROM (
    SELECT paradedb.get_local_doc_estimate('pa_ao_idx'::regclass,
               '{"parse_with_field":{"field":"description","query_string":"laptop"}}') AS e
    FROM gp_dist_random('gp_id') OFFSET 0) s;
SELECT sum(e) FROM (
    SELECT paradedb.get_local_doc_estimate(
               (SELECT indexrelid FROM pg_index WHERE indrelid = 'pa_ao_1_prt_p201507'::regclass),
               '{"parse_with_field":{"field":"description","query_string":"laptop"}}') AS e
    FROM gp_dist_random('gp_id') OFFSET 0) s;

DROP TABLE pa_heap, pa_ao, pa_aocs CASCADE;
