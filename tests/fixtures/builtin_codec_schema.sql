CREATE TABLE codec_values (
    id UUID NOT NULL,
    signed_on DATE NOT NULL,
    starts_at TIME NOT NULL,
    local_timestamp TIMESTAMP NOT NULL,
    instant TIMESTAMPTZ NOT NULL,
    amount NUMERIC NOT NULL,
    document JSON NOT NULL,
    binary_document JSONB NOT NULL,
    numbers INTEGER[] NOT NULL
);
