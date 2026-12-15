CREATE SCHEMA IF NOT EXISTS spatial;
CREATE EXTENSION IF NOT EXISTS postgis WITH SCHEMA spatial;
CREATE SCHEMA topology;
CREATE EXTENSION postgis_topology WITH SCHEMA topology;

CREATE TABLE public.spatial_topology_sample (
    id integer PRIMARY KEY,
    topo topology.topogeometry NOT NULL,
    element topology.topoelement,
    elements topology.topoelementarray,
    face_edge topology.getfaceedges_returntype NOT NULL,
    diagnostic topology.validatetopology_returntype NOT NULL
);
