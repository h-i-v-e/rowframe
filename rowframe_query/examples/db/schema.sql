CREATE TABLE account (
    id bigint PRIMARY KEY,
    email text,
    display_name text,
    account_type text NOT NULL
);

CREATE SCHEMA app;
CREATE TYPE app.booking_state AS ENUM ('pending_review', 'ready');
CREATE TABLE app.booking (
    id bigint PRIMARY KEY,
    state app.booking_state NOT NULL
);
