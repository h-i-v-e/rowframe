CREATE TEMP TABLE sample AS
SELECT i AS id, 7 * i AS score, md5(i::text) AS label, i % 3 = 0 AS active,
       decode(md5(i::text), 'hex') AS payload
FROM generate_series(1::bigint, 8192) AS i;
ALTER TABLE sample ADD PRIMARY KEY (id);
ANALYZE sample;
