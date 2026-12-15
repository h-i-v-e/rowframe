CREATE TABLE sample (
    id bigint PRIMARY KEY,
    score bigint NOT NULL,
    label text NOT NULL,
    active boolean NOT NULL,
    payload bytea NOT NULL
);
