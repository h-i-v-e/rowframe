INSERT INTO public.spatial_sample (id, geom, geog, observed_at, cost) VALUES
    (1, 'SRID=4326;LINESTRING ZM (1 2 3 4,5 6 7 8)'::spatial.geometry,
        'SRID=4326;POINT(174.75 -36.875)'::spatial.geography,
        '2020-01-02 03:04:05.123456+00', 123456.780),
    (2, 'POINT EMPTY'::spatial.geometry, NULL, NULL, NULL);

INSERT INTO public.spatial_aux_sample (id, geom, envelope2, envelope3, dump)
SELECT id, geom, spatial.Box2D(geom), spatial.Box3D(geom),
       ROW(ARRAY[2, 1], geom)::spatial.geometry_dump
FROM public.spatial_sample WHERE id = 1;

SET search_path = pg_catalog, spatial;

WITH sample AS (
    SELECT id, geom, spatial.ST_AddBand(spatial.ST_MakeEmptyRaster(
        2, 3, 10, 20, 0.5, -0.5, 0, 0, 4326), '8BUI'::text, 7, 255) AS rast
    FROM public.spatial_sample WHERE id = 1
)
INSERT INTO public.spatial_raster_sample (id, geom, rast, pixel, add_band, raster_band, reclass, stats, merge)
SELECT id, geom, rast, ROW(geom, 7)::spatial.geomval,
       ROW(NULL, '8BUI', 7, 255)::spatial.addbandarg,
       ROW(rast, 1)::spatial.rastbandarg,
       ROW(1, '[0-100]:1,(100-255]:2', '8BUI', NULL)::spatial.reclassarg,
       spatial.ST_SummaryStats(rast), ROW(1, 'LAST')::spatial.unionarg
FROM sample;

INSERT INTO public.spatial_topology_sample (id, topo, element, elements, face_edge, diagnostic) VALUES
    (1, ROW(1, 2, 5000000000, 3)::topology.topogeometry,
        ARRAY[5000000000, 2]::topology.topoelement,
        '[0:1][1:2]={{5000000000,2},{-3,4}}'::topology.topoelementarray,
        ROW(1, -5000000000)::topology.getfaceedges_returntype,
        ROW('Topology diagnostic', 5000000000, NULL)::topology.validatetopology_returntype);
