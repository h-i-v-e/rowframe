CREATE TABLE serde_item (
    id BIGINT PRIMARY KEY,
    label TEXT NOT NULL,
    note TEXT,
    payload BYTEA
);
