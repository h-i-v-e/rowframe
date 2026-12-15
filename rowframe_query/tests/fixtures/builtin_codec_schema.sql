CREATE TABLE codec_values (
    id UUID NOT NULL,
    signed_on DATE NOT NULL,
    starts_at TIME,
    local_timestamp TIMESTAMP NOT NULL,
    instant TIMESTAMPTZ NOT NULL,
    amount NUMERIC,
    document JSON NOT NULL,
    binary_document JSONB NOT NULL,
    numbers INTEGER[] NOT NULL,
    dates DATE[] NOT NULL,
    times TIME[] NOT NULL,
    local_timestamps TIMESTAMP[] NOT NULL,
    instants TIMESTAMPTZ[] NOT NULL,
    amounts NUMERIC[]
);
