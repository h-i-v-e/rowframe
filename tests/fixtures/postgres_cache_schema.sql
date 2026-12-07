CREATE SCHEMA rowframe_query_cache_fixture;

CREATE TYPE rowframe_query_cache_fixture.shade AS ENUM ('red', 'blue');

CREATE TABLE rowframe_query_cache_fixture.items (
    id BIGINT PRIMARY KEY,
    shade rowframe_query_cache_fixture.shade NOT NULL
);

CREATE TABLE rowframe_query_cache_fixture.path_items (
    label VARCHAR(12) NOT NULL
);
