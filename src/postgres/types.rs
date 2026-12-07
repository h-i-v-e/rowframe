//! PostgreSQL parameter types identified by their wire protocol OIDs.
//!
//! The named types come from the [PostgreSQL type catalog], including arrays
//! and pseudo-types. Type availability depends on the server.
//!
//! [PostgreSQL type catalog]: https://github.com/postgres/postgres/blob/13a3222f3691eff3be8f9b62e5dceef24ae5ed78/src/include/catalog/pg_type.dat

#![allow(non_upper_case_globals)]

use super::ParamType;

/// Construct a parameter type from an explicit PostgreSQL OID.
pub const fn from_oid(oid: u32) -> ParamType {
    ParamType::from_code(oid)
}

/// Return the PostgreSQL wire protocol OID for a parameter type.
pub const fn oid(ty: ParamType) -> u32 {
    ty.code()
}

macro_rules! param_types {
    (
        $(
            $variant:ident = $oid:literal, $catalog_name:literal
            $(, $array:ident = $array_oid:literal)?;
        )*
    ) => {
        $(
            #[doc = concat!("PostgreSQL catalog type `", $catalog_name, "`.")]
            pub const $variant: ParamType = from_oid($oid);
            $(
                #[doc = concat!("PostgreSQL array of catalog type `", $catalog_name, "`.")]
                pub const $array: ParamType = from_oid($array_oid);
            )?
        )*

        pub(crate) fn name(code: u32) -> Option<&'static str> {
            match code {
                $(
                    $oid => Some(stringify!($variant)),
                    $($array_oid => Some(stringify!($array)),)?
                )*
                _ => None,
            }
        }

        #[cfg(feature = "postgres-array")]
        pub(super) fn array_type(element: ParamType) -> Option<(ParamType, &'static str)> {
            match element {
                $($($variant => Some(($array, $catalog_name)),)?)*
                _ => None,
            }
        }

        #[cfg(feature = "postgres-array")]
        pub(super) fn array_element(array: ParamType) -> Option<ParamType> {
            match array {
                $($($array => Some($variant),)?)*
                _ => None,
            }
        }

        #[cfg(feature = "postgres-array")]
        pub(super) fn is_catalog_name(name: &str) -> bool {
            matches!(name, $($catalog_name)|*)
        }

    };
}

// Entries follow pg_type.dat order, with generated array variants listed beside their element types.
param_types! {
    Boolean = 16, "bool", BooleanArray = 1000;
    Bytea = 17, "bytea", ByteaArray = 1001;
    Char = 18, "char", CharArray = 1002;
    Name = 19, "name", NameArray = 1003;
    BigInt = 20, "int8", BigIntArray = 1016;
    SmallInt = 21, "int2", SmallIntArray = 1005;
    Int2Vector = 22, "int2vector", Int2VectorArray = 1006;
    Integer = 23, "int4", IntegerArray = 1007;
    RegProc = 24, "regproc", RegProcArray = 1008;
    Text = 25, "text", TextArray = 1009;
    Oid = 26, "oid", OidArray = 1028;
    Tid = 27, "tid", TidArray = 1010;
    Xid = 28, "xid", XidArray = 1011;
    Cid = 29, "cid", CidArray = 1012;
    OidVector = 30, "oidvector", OidVectorArray = 1013;
    PgType = 71, "pg_type", PgTypeArray = 210;
    PgAttribute = 75, "pg_attribute", PgAttributeArray = 270;
    PgProc = 81, "pg_proc", PgProcArray = 272;
    PgClass = 83, "pg_class", PgClassArray = 273;
    Json = 114, "json", JsonArray = 199;
    Xml = 142, "xml", XmlArray = 143;
    PgNodeTree = 194, "pg_node_tree";
    PgNDistinct = 3361, "pg_ndistinct";
    PgDependencies = 3402, "pg_dependencies";
    PgMcvList = 5017, "pg_mcv_list";
    PgDdlCommand = 32, "pg_ddl_command";
    Xid8 = 5069, "xid8", Xid8Array = 271;
    Point = 600, "point", PointArray = 1017;
    LineSegment = 601, "lseg", LineSegmentArray = 1018;
    Path = 602, "path", PathArray = 1019;
    Box = 603, "box", BoxArray = 1020;
    Polygon = 604, "polygon", PolygonArray = 1027;
    Line = 628, "line", LineArray = 629;
    Real = 700, "float4", RealArray = 1021;
    DoublePrecision = 701, "float8", DoublePrecisionArray = 1022;
    Unknown = 705, "unknown";
    Circle = 718, "circle", CircleArray = 719;
    Money = 790, "money", MoneyArray = 791;
    MacAddr = 829, "macaddr", MacAddrArray = 1040;
    Inet = 869, "inet", InetArray = 1041;
    Cidr = 650, "cidr", CidrArray = 651;
    MacAddr8 = 774, "macaddr8", MacAddr8Array = 775;
    AclItem = 1033, "aclitem", AclItemArray = 1034;
    BpChar = 1042, "bpchar", BpCharArray = 1014;
    VarChar = 1043, "varchar", VarCharArray = 1015;
    Date = 1082, "date", DateArray = 1182;
    Time = 1083, "time", TimeArray = 1183;
    Timestamp = 1114, "timestamp", TimestampArray = 1115;
    TimestampTz = 1184, "timestamptz", TimestampTzArray = 1185;
    Interval = 1186, "interval", IntervalArray = 1187;
    TimeTz = 1266, "timetz", TimeTzArray = 1270;
    Bit = 1560, "bit", BitArray = 1561;
    VarBit = 1562, "varbit", VarBitArray = 1563;
    Numeric = 1700, "numeric", NumericArray = 1231;
    RefCursor = 1790, "refcursor", RefCursorArray = 2201;
    RegProcedure = 2202, "regprocedure", RegProcedureArray = 2207;
    RegOper = 2203, "regoper", RegOperArray = 2208;
    RegOperator = 2204, "regoperator", RegOperatorArray = 2209;
    RegClass = 2205, "regclass", RegClassArray = 2210;
    RegCollation = 4191, "regcollation", RegCollationArray = 4192;
    RegType = 2206, "regtype", RegTypeArray = 2211;
    RegRole = 4096, "regrole", RegRoleArray = 4097;
    RegNamespace = 4089, "regnamespace", RegNamespaceArray = 4090;
    RegDatabase = 6490, "regdatabase", RegDatabaseArray = 6491;
    Uuid = 2950, "uuid", UuidArray = 2951;
    PgLsn = 3220, "pg_lsn", PgLsnArray = 3221;
    TsVector = 3614, "tsvector", TsVectorArray = 3643;
    GtsVector = 3642, "gtsvector", GtsVectorArray = 3644;
    TsQuery = 3615, "tsquery", TsQueryArray = 3645;
    RegConfig = 3734, "regconfig", RegConfigArray = 3735;
    RegDictionary = 3769, "regdictionary", RegDictionaryArray = 3770;
    Jsonb = 3802, "jsonb", JsonbArray = 3807;
    JsonPath = 4072, "jsonpath", JsonPathArray = 4073;
    TxidSnapshot = 2970, "txid_snapshot", TxidSnapshotArray = 2949;
    PgSnapshot = 5038, "pg_snapshot", PgSnapshotArray = 5039;
    IntegerRange = 3904, "int4range", IntegerRangeArray = 3905;
    NumericRange = 3906, "numrange", NumericRangeArray = 3907;
    TimestampRange = 3908, "tsrange", TimestampRangeArray = 3909;
    TimestampTzRange = 3910, "tstzrange", TimestampTzRangeArray = 3911;
    DateRange = 3912, "daterange", DateRangeArray = 3913;
    BigIntRange = 3926, "int8range", BigIntRangeArray = 3927;
    IntegerMultirange = 4451, "int4multirange", IntegerMultirangeArray = 6150;
    NumericMultirange = 4532, "nummultirange", NumericMultirangeArray = 6151;
    TimestampMultirange = 4533, "tsmultirange", TimestampMultirangeArray = 6152;
    TimestampTzMultirange = 4534, "tstzmultirange", TimestampTzMultirangeArray = 6153;
    DateMultirange = 4535, "datemultirange", DateMultirangeArray = 6155;
    BigIntMultirange = 4536, "int8multirange", BigIntMultirangeArray = 6157;
    Record = 2249, "record", RecordArray = 2287;
    CString = 2275, "cstring", CStringArray = 1263;
    Any = 2276, "any";
    AnyArray = 2277, "anyarray";
    Void = 2278, "void";
    Trigger = 2279, "trigger";
    EventTrigger = 3838, "event_trigger";
    LanguageHandler = 2280, "language_handler";
    Internal = 2281, "internal";
    AnyElement = 2283, "anyelement";
    AnyNonArray = 2776, "anynonarray";
    AnyEnum = 3500, "anyenum";
    FdwHandler = 3115, "fdw_handler";
    IndexAmHandler = 325, "index_am_handler";
    TsmHandler = 3310, "tsm_handler";
    TableAmHandler = 269, "table_am_handler";
    AnyRange = 3831, "anyrange";
    AnyCompatible = 5077, "anycompatible";
    AnyCompatibleArray = 5078, "anycompatiblearray";
    AnyCompatibleNonArray = 5079, "anycompatiblenonarray";
    AnyCompatibleRange = 5080, "anycompatiblerange";
    AnyMultirange = 4537, "anymultirange";
    AnyCompatibleMultirange = 4538, "anycompatiblemultirange";
    PgBrinBloomSummary = 4600, "pg_brin_bloom_summary";
    PgBrinMinMaxMultiSummary = 4601, "pg_brin_minmax_multi_summary";
    Oid8 = 6437, "oid8", Oid8Array = 6442;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_parameter_types_to_wire_oids() {
        assert_eq!(oid(ParamType::Infer), 0);
        assert_eq!(oid(IntegerArray), 1007);
        assert_eq!(oid(IntegerRange), 3904);
        assert_eq!(oid(RecordArray), 2287);
        assert_eq!(oid(RegDatabaseArray), 6491);
        assert_eq!(oid(Oid8Array), 6442);
        assert_eq!(oid(from_oid(u32::MAX)), u32::MAX);
        assert_eq!(from_oid(0), ParamType::Infer);
        for (common, postgres) in [
            (ParamType::Boolean, Boolean),
            (ParamType::Blob, Bytea),
            (ParamType::BigInt, BigInt),
            (ParamType::SmallInt, SmallInt),
            (ParamType::Integer, Integer),
            (ParamType::Text, Text),
            (ParamType::Real, Real),
            (ParamType::DoublePrecision, DoublePrecision),
        ] {
            assert_eq!(common, postgres);
        }
    }
}
