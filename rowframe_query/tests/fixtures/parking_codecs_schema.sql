CREATE SCHEMA parking_codec_test;
CREATE TYPE parking_codec_test._role_type AS ENUM ('unused');
CREATE TYPE parking_codec_test.role_type AS ENUM ('authenticated_user', 'platform_admin');
CREATE TABLE parking_codec_test.account (
    id BIGINT PRIMARY KEY,
    roles parking_codec_test.role_type[],
    primary_role parking_codec_test.role_type
);
CREATE TABLE parking_codec_test.parking_session (
    id BIGINT PRIMARY KEY,
    entervo_duration INTERVAL
);
