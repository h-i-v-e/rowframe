use std::collections::BTreeMap;

use proc_macro2::{Ident, Span, TokenStream};
use quote::quote;
use schema_conform::{
    Schema,
    schema::{ColumnType, PostgresExtension},
};
use syn::Lifetime;

pub(crate) const EXTENSIONS: &[PostgresExtension<'_>] = &[
    PostgresExtension {
        name: "postgis",
        default_schema: "public",
        fixed_schema: false,
        types: &["geometry", "geography", "box2d", "box3d", "geometry_dump"],
    },
    PostgresExtension {
        name: "postgis_raster",
        default_schema: "public",
        fixed_schema: false,
        types: &[
            "raster",
            "geomval",
            "addbandarg",
            "rastbandarg",
            "reclassarg",
            "summarystats",
            "unionarg",
        ],
    },
    PostgresExtension {
        name: "postgis_topology",
        default_schema: "topology",
        fixed_schema: true,
        types: &[
            "topogeometry",
            "topoelement",
            "topoelementarray",
            "getfaceedges_returntype",
            "validatetopology_returntype",
        ],
    },
];

#[derive(Clone, Copy, Eq, PartialEq)]
pub(in crate::query) enum Spatial {
    Geometry,
    Geography,
    Box2d,
    Box3d,
    GeometryDump,
    Raster,
    GeomVal,
    AddBandArg,
    RastBandArg,
    ReclassArg,
    SummaryStats,
    UnionArg,
    TopoGeometry,
    TopoElement,
    TopoElementArray,
    GetFaceEdgesResult,
    ValidateTopologyResult,
}

impl Spatial {
    fn from_sql(extension: &str, name: &str) -> Option<Self> {
        Some(match (extension, name) {
            ("postgis", "geometry") => Self::Geometry,
            ("postgis", "geography") => Self::Geography,
            ("postgis", "box2d") => Self::Box2d,
            ("postgis", "box3d") => Self::Box3d,
            ("postgis", "geometry_dump") => Self::GeometryDump,
            ("postgis_raster", "raster") => Self::Raster,
            ("postgis_raster", "geomval") => Self::GeomVal,
            ("postgis_raster", "addbandarg") => Self::AddBandArg,
            ("postgis_raster", "rastbandarg") => Self::RastBandArg,
            ("postgis_raster", "reclassarg") => Self::ReclassArg,
            ("postgis_raster", "summarystats") => Self::SummaryStats,
            ("postgis_raster", "unionarg") => Self::UnionArg,
            ("postgis_topology", "topogeometry") => Self::TopoGeometry,
            ("postgis_topology", "topoelement") => Self::TopoElement,
            ("postgis_topology", "topoelementarray") => Self::TopoElementArray,
            ("postgis_topology", "getfaceedges_returntype") => Self::GetFaceEdgesResult,
            ("postgis_topology", "validatetopology_returntype") => Self::ValidateTopologyResult,
            _ => return None,
        })
    }

    pub(super) fn feature(self) -> Option<&'static str> {
        let (name, enabled) = match self {
            Self::Raster
            | Self::GeomVal
            | Self::AddBandArg
            | Self::RastBandArg
            | Self::ReclassArg
            | Self::SummaryStats
            | Self::UnionArg => (
                "postgres-postgis-raster",
                cfg!(feature = "postgres-postgis-raster"),
            ),
            Self::TopoGeometry
            | Self::TopoElement
            | Self::TopoElementArray
            | Self::GetFaceEdgesResult
            | Self::ValidateTopologyResult => (
                "postgres-postgis-topology",
                cfg!(feature = "postgres-postgis-topology"),
            ),
            _ => ("postgres-postgis", cfg!(feature = "postgres-postgis")),
        };
        (!enabled).then_some(name)
    }

    pub(super) fn text_result(self) -> bool {
        matches!(
            self,
            Self::Box2d | Self::Box3d | Self::Raster | Self::RastBandArg
        )
    }

    pub(super) fn binary_parameter(self) -> bool {
        matches!(
            self,
            Self::Geometry
                | Self::Geography
                | Self::AddBandArg
                | Self::ReclassArg
                | Self::SummaryStats
                | Self::UnionArg
        )
    }

    pub(super) fn bindable(self) -> bool {
        !matches!(
            self,
            Self::GetFaceEdgesResult | Self::ValidateTopologyResult
        )
    }

    pub(super) fn borrows(self, owned: bool) -> bool {
        matches!(
            self,
            Self::GeometryDump | Self::GeomVal | Self::RastBandArg | Self::ValidateTopologyResult
        ) || (!owned && matches!(self, Self::Geometry | Self::Geography | Self::Raster))
    }

    pub(super) fn name(self, owned: bool) -> &'static str {
        match self {
            Self::Geometry if !owned => "GeometryRef",
            Self::Geography if !owned => "GeographyRef",
            Self::Raster if !owned => "RasterRef",
            Self::Geometry => "Geometry",
            Self::Geography => "Geography",
            Self::Raster => "Raster",
            Self::Box2d => "Box2d",
            Self::Box3d => "Box3d",
            Self::GeometryDump => "GeometryDump",
            Self::GeomVal => "GeomVal",
            Self::AddBandArg => "AddBandArg",
            Self::RastBandArg => "RastBandArg",
            Self::ReclassArg => "ReclassArg",
            Self::SummaryStats => "SummaryStats",
            Self::UnionArg => "UnionArg",
            Self::TopoGeometry => "TopoGeometry",
            Self::TopoElement => "TopoElement",
            Self::TopoElementArray => "TopoElementArray",
            Self::GetFaceEdgesResult => "GetFaceEdgesResult",
            Self::ValidateTopologyResult => "ValidateTopologyResult",
        }
    }

    pub(super) fn tokens(self, owned: bool, row: &Lifetime, runtime: &TokenStream) -> TokenStream {
        let name = Ident::new(self.name(owned), Span::mixed_site());
        let generics = self.borrows(owned).then(|| quote!(<#row>));
        quote!(#runtime::rowframe::postgres::postgis::#name #generics)
    }
}

#[derive(Default)]
pub(super) struct SpatialTypes(BTreeMap<String, Spatial>);

impl SpatialTypes {
    pub(super) fn from_schema(schema: &Schema) -> Self {
        Self(
            schema
                .postgres_external_types()
                .filter_map(|ty| {
                    Spatial::from_sql(ty.extension?, ty.name)
                        .map(|spatial| (ty.sql_name.to_owned(), spatial))
                })
                .collect(),
        )
    }

    pub(super) fn get(&self, ty: &ColumnType) -> Option<Spatial> {
        self.0.get(ty.postgres_base_type_name()?).copied()
    }

    pub(super) fn rust_hint(&self, name: &str) -> Option<ColumnType> {
        let mut matched = self
            .0
            .iter()
            .filter(|&(_, spatial)| spatial.name(false) == name || spatial.name(true) == name);
        let (name, _) = matched.next()?;
        matched
            .next()
            .is_none()
            .then(|| ColumnType::PostgresSpecific(name.clone()))
    }
}
