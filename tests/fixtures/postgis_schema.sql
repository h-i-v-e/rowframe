CREATE SCHEMA spatial;
CREATE EXTENSION postgis WITH SCHEMA spatial;

CREATE TABLE public.spatial_sample (
    id integer PRIMARY KEY,
    geom spatial.geometry NOT NULL,
    geog spatial.geography,
    observed_at timestamptz,
    cost numeric(12, 3)
);

CREATE TABLE public.spatial_aux_sample (
    id integer PRIMARY KEY,
    geom spatial.geometry NOT NULL,
    envelope2 spatial.box2d NOT NULL,
    envelope3 spatial.box3d NOT NULL,
    dump spatial.geometry_dump NOT NULL
);
