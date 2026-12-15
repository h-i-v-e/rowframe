CREATE TABLE account_membership (
    tenant_id BIGINT NOT NULL,
    email VARCHAR(100) NOT NULL,
    display_name TEXT,
    UNIQUE (tenant_id, email)
);
