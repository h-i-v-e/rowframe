CREATE SCHEMA app;
CREATE TYPE app.booking_state AS ENUM ('provisional', 'confirmed');
CREATE TABLE app.booking (
    id BIGINT PRIMARY KEY,
    state app.booking_state
);
