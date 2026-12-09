CREATE SCHEMA IF NOT EXISTS spatial;
CREATE EXTENSION IF NOT EXISTS postgis WITH SCHEMA spatial;
CREATE EXTENSION postgis_raster WITH SCHEMA spatial;

CREATE TABLE public.spatial_raster_sample (
    id integer PRIMARY KEY,
    geom spatial.geometry NOT NULL,
    rast spatial.raster NOT NULL,
    pixel spatial.geomval NOT NULL,
    add_band spatial.addbandarg NOT NULL,
    raster_band spatial.rastbandarg NOT NULL,
    reclass spatial.reclassarg NOT NULL,
    stats spatial.summarystats NOT NULL,
    merge spatial.unionarg NOT NULL
);
