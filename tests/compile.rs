use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

const SCHEMA: &str = include_str!("fixtures/schema.sql");
const BY_ID: &str = include_str!("fixtures/by_id.sql");
const NAMED_BY_ID: &str = include_str!("fixtures/named_by_id.sql");
const CONSUMER: &str = include_str!("fixtures/consumer.rs");

#[test]
fn default_schema_and_file_query_changes_are_rechecked() {
    let scratch = Scratch::new();
    let root = &scratch.0;
    fs::create_dir(root.join("src")).unwrap();
    fs::create_dir(root.join("db")).unwrap();
    fs::write(
        root.join("Cargo.toml"),
        format!(
            r#"[package]
name = "query-consumer"
version = "0.0.0"
edition = "2024"

[dependencies]
rf = {{ package = "rowframe-query", path = {:?} }}
serde_json = {{ version = "1", optional = true }}

[features]
json-output = ["rf/serde", "dep:serde_json"]
probe-json = ["dep:serde_json"]
chrono-codec = ["rf/chrono"]
sqlite-fixtures = ["rf/sqlite-test"]
"#,
            env!("CARGO_MANIFEST_DIR"),
        ),
    )
    .unwrap();
    let consumer = root.join("src/lib.rs");
    fs::write(&consumer, CONSUMER).unwrap();
    let schema = root.join("db/schema.sql");
    let by_id = root.join("db/by_id.sql");
    fs::write(&schema, SCHEMA).unwrap();
    fs::write(&by_id, BY_ID).unwrap();
    let named_by_id = root.join("db/named_by_id.sql");
    fs::write(&named_by_id, NAMED_BY_ID).unwrap();

    let first = check(root, &[]);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );

    let serde_disabled = check(root, &["--features", "probe-json"]);
    let diagnostic = String::from_utf8_lossy(&serde_disabled.stderr);
    assert!(
        !serde_disabled.status.success() && diagnostic.contains("Serialize"),
        "expected serialization to require the rowframe-query serde feature: {diagnostic}"
    );

    let serde_enabled = check(root, &["--features", "json-output"]);
    assert!(
        serde_enabled.status.success(),
        "{}",
        String::from_utf8_lossy(&serde_enabled.stderr)
    );

    check_serde_option_diagnostics(root, &consumer);
    check_codec_feature(root, &schema, &consumer);
    check_catalog_snapshot(root, &consumer);
    fs::write(&schema, SCHEMA).unwrap();
    check_sqlite_feature(root, &consumer);
    check_concatenated_query_files(root, &consumer);
    check_fragment_diagnostics(root, &consumer);
    fs::write(&consumer, CONSUMER).unwrap();

    fs::write(&named_by_id, NAMED_BY_ID.replace(":id", ":unknown")).unwrap();
    let missing_field = check(root, &[]);
    let diagnostic = String::from_utf8_lossy(&missing_field.stderr);
    assert!(
        !missing_field.status.success()
            && diagnostic.contains("no field")
            && diagnostic.contains("unknown"),
        "expected an unknown-field error after editing the named SQL file: {diagnostic}"
    );

    fs::write(&named_by_id, "SELECT id FROM account WHERE :id IS NULL").unwrap();
    let unknown_type = check(root, &[]);
    let diagnostic = String::from_utf8_lossy(&unknown_type.stderr);
    assert!(
        !unknown_type.status.success() && diagnostic.contains(":id") && diagnostic.contains("cast"),
        "expected a cast hint for an unresolved named parameter: {diagnostic}"
    );

    fs::write(&named_by_id, NAMED_BY_ID).unwrap();
    fs::write(&consumer, CONSUMER.replace("pub id: i64", "pub id: i32")).unwrap();
    let wrong_field_type = check(root, &[]);
    let diagnostic = String::from_utf8_lossy(&wrong_field_type.stderr);
    assert!(
        !wrong_field_type.status.success()
            && diagnostic.contains("NamedParameter")
            && diagnostic.contains("BigInt"),
        "expected a type error for the bigint named parameter: {diagnostic}"
    );
    fs::write(&consumer, CONSUMER).unwrap();

    fs::write(
        &by_id,
        "SELECT id, display_name, email FROM account WHERE id = $1\n",
    )
    .unwrap();
    let reordered = check(root, &[]);
    let diagnostic = String::from_utf8_lossy(&reordered.stderr);
    assert!(
        !reordered.status.success()
            && diagnostic.contains("by_id")
            && diagnostic.contains("same result column names and order"),
        "expected a projection error for the changed SQL file: {diagnostic}"
    );

    fs::write(&by_id, BY_ID).unwrap();
    let restored = check(root, &[]);
    assert!(
        restored.status.success(),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );

    fs::write(&schema, SCHEMA.replace("email TEXT NOT NULL", "email TEXT")).unwrap();
    let nullable = check(root, &[]);
    let diagnostic = String::from_utf8_lossy(&nullable.stderr);
    assert!(
        !nullable.status.success()
            && diagnostic.contains("mismatched types")
            && diagnostic.contains("Option<&str>"),
        "expected an inferred type error for the changed default schema: {diagnostic}"
    );

    fs::write(&schema, SCHEMA.replace("PRIMARY KEY", "NOT NULL")).unwrap();
    let without_key = check(root, &[]);
    let diagnostic = String::from_utf8_lossy(&without_key.stderr);
    assert!(
        !without_key.status.success()
            && diagnostic.contains("mismatched types")
            && diagnostic.contains("TypedResponse"),
        "expected the lookup to lose its optional result after removing the key: {diagnostic}"
    );
}

fn check_concatenated_query_files(root: &Path, consumer: &Path) {
    fs::write(
        consumer,
        r#"
use rf::{Error, QueryExecutor, SingleRow, TypedResponse, query_row};

#[query_row(
    queries(
        by_id(id: i64) = concat!(ACCOUNT_SELECT, BY_ID),
        by_email(email: &str) = concat!(ACCOUNT_SELECT, " WHERE email = $1"),
    ),
    fragments(
        ACCOUNT_SELECT = file("db/account_select.sql"),
        BY_ID = concat!(" ", file("db/account_filter.sql")),
    ),
)]
pub struct Account;

pub async fn lookup<C: QueryExecutor>(
    db: &mut C,
) -> Result<Option<SingleRow<C::Response<'_>, Account<'static>>>, Error> {
    Account::by_id(db, 42).await
}

pub async fn lookup_by_email<'a, C: QueryExecutor>(
    db: &'a mut C,
    email: &str,
) -> Result<TypedResponse<C::Response<'a>, Account<'static>>, Error> {
    Account::by_email(db, email).await
}
"#,
    )
    .unwrap();
    let select = root.join("db/account_select.sql");
    let filter = root.join("db/account_filter.sql");
    fs::write(&select, "SELECT id, email FROM account").unwrap();
    fs::write(&filter, "WHERE id = $1").unwrap();
    let composed = check(root, &[]);
    assert!(
        composed.status.success(),
        "{}",
        String::from_utf8_lossy(&composed.stderr)
    );

    fs::write(&filter, "WHERE id >= $1").unwrap();
    let wider = check(root, &[]);
    let diagnostic = String::from_utf8_lossy(&wider.stderr);
    assert!(
        !wider.status.success()
            && diagnostic.contains("mismatched types")
            && diagnostic.contains("TypedResponse"),
        "expected a many-row result after changing the filter: {diagnostic}"
    );

    fs::write(&filter, "WHERE id = $1").unwrap();
    let restored = check(root, &[]);
    assert!(
        restored.status.success(),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );

    fs::write(&select, "SELECT id, missing_email FROM account").unwrap();
    let invalid = check(root, &[]);
    let diagnostic = String::from_utf8_lossy(&invalid.stderr);
    assert!(
        !invalid.status.success() && diagnostic.contains("missing_email"),
        "expected a schema error after changing the projection: {diagnostic}"
    );
}

fn check_fragment_diagnostics(root: &Path, consumer: &Path) {
    fs::write(
        consumer,
        r#"
use rf::query_row;

#[query_row(queries(read = concat!(MISSING, " ORDER BY id")))]
struct Unknown;

#[query_row(fragments(BASE = "SELECT id", BASE = "SELECT email"), queries(read = BASE))]
struct Duplicate;

#[query_row(fragments(FIRST = concat!(SECOND, " "), SECOND = FIRST), queries(read = FIRST))]
struct Cycle;
"#,
    )
    .unwrap();
    let invalid = check(root, &[]);
    let diagnostic = String::from_utf8_lossy(&invalid.stderr);
    assert!(!invalid.status.success(), "{diagnostic}");
    for expected in [
        "unknown SQL fragment `MISSING`",
        "duplicate SQL fragment `BASE`",
        "cyclic SQL fragment reference to `FIRST`",
    ] {
        assert!(
            diagnostic.contains(expected),
            "expected {expected}: {diagnostic}"
        );
    }
}

fn check_sqlite_feature(root: &Path, consumer: &Path) {
    fs::write(
        consumer,
        r#"
#[rf::query_row(
    queries(by_id(id: i64) = "SELECT id FROM account WHERE id = $1"),
    sqlite_queries(by_id = file("db/sqlite_by_id.sql")),
)]
pub struct AccountId;
"#,
    )
    .unwrap();

    let production = check(root, &[]);
    assert!(
        production.status.success(),
        "{}",
        String::from_utf8_lossy(&production.stderr)
    );

    let sqlite = check(root, &["--features", "sqlite-fixtures"]);
    let diagnostic = String::from_utf8_lossy(&sqlite.stderr);
    assert!(
        !sqlite.status.success()
            && diagnostic.contains("could not read SQL file")
            && diagnostic.contains("sqlite_by_id.sql"),
        "expected the SQLite feature to load the override: {diagnostic}"
    );

    fs::write(
        root.join("db/sqlite_by_id.sql"),
        "SELECT id FROM account WHERE id = ?1",
    )
    .unwrap();
    let sqlite = check(root, &["--features", "sqlite-fixtures"]);
    assert!(
        sqlite.status.success(),
        "{}",
        String::from_utf8_lossy(&sqlite.stderr)
    );
}

fn check_catalog_snapshot(root: &Path, consumer: &Path) {
    let catalog_path = root.join("db/query-catalog.json");
    let catalog = r#"{
        "version": 1,
        "namespaces": ["public"],
        "types": [],
        "relations": [{
            "schema": "public",
            "name": "item",
            "kind": "table",
            "columns": [{
                "name": "id",
                "nullable": false,
                "type": {"kind": "builtin", "name": "int8", "spelling": "bigint", "array": false}
            }],
            "keys": [{"name": "item_pkey", "kind": "primary_key", "columns": ["id"]}]
        }]
    }"#;
    let source = r#"
#[rf::query_row(
    catalog = "db/query-catalog.json",
    queries(
        delete(id: i64) = "DELETE FROM item WHERE id = $1",
        by_id(id: i64) = "SELECT id FROM item WHERE id = $1",
    ),
)]
pub struct Item;

pub async fn query(db: &mut impl rf::QueryExecutor) -> Result<Option<Item>, rf::Error> {
    let _: rf::rowframe::postgres::ExecuteResult = Item::delete(db, 1).await?;
    Item::by_id(db, 2).await
}
"#;
    fs::write(&catalog_path, catalog).unwrap();
    let schema_path = root.join("db/schema.sql");
    let previous_schema = fs::read_to_string(&schema_path).unwrap();
    let conventional = source.replace("    catalog = \"db/query-catalog.json\",\n", "");
    fs::write(consumer, &conventional).unwrap();

    let without_key = "CREATE TABLE item (id BIGINT NOT NULL);";
    fs::write(&schema_path, without_key).unwrap();
    let changed = check(root, &[]);
    let diagnostic = String::from_utf8_lossy(&changed.stderr);
    assert!(
        !changed.status.success() && diagnostic.contains("TypedResponse"),
        "expected the SQL declaration to take precedence over the catalog's key: {diagnostic}"
    );

    fs::write(&schema_path, "CREATE TABLE item (id BIGINT PRIMARY KEY);").unwrap();
    let refreshed = check(root, &[]);
    assert!(
        refreshed.status.success(),
        "{}",
        String::from_utf8_lossy(&refreshed.stderr)
    );

    fs::remove_file(&schema_path).unwrap();
    let conventional_catalog = check(root, &[]);
    assert!(
        conventional_catalog.status.success(),
        "{}",
        String::from_utf8_lossy(&conventional_catalog.stderr)
    );

    fs::write(
        &catalog_path,
        catalog.replace(
            r#"[{"name": "item_pkey", "kind": "primary_key", "columns": ["id"]}]"#,
            "[]",
        ),
    )
    .unwrap();
    let changed = check(root, &[]);
    let diagnostic = String::from_utf8_lossy(&changed.stderr);
    assert!(
        !changed.status.success()
            && diagnostic.contains("mismatched types")
            && diagnostic.contains("TypedResponse"),
        "expected the edited conventional catalog key to change the return type: {diagnostic}"
    );

    fs::write(&schema_path, without_key).unwrap();
    fs::write(&catalog_path, catalog).unwrap();
    fs::write(consumer, source).unwrap();
    let explicit = check(root, &[]);
    assert!(
        explicit.status.success(),
        "{}",
        String::from_utf8_lossy(&explicit.stderr)
    );

    fs::write(
        consumer,
        source.replacen("catalog =", "schema = \"db/schema.sql\", catalog =", 1),
    )
    .unwrap();
    let conflict = check(root, &[]);
    let diagnostic = String::from_utf8_lossy(&conflict.stderr);
    assert!(
        !conflict.status.success()
            && diagnostic.contains("`catalog` and `schema` are mutually exclusive"),
        "expected an error for two schema inputs: {diagnostic}"
    );

    fs::remove_file(&catalog_path).unwrap();
    fs::write(&schema_path, previous_schema).unwrap();
}

fn check_codec_feature(root: &Path, schema: &Path, consumer: &Path) {
    fs::write(
        schema,
        "CREATE TABLE date_sample (id BIGINT PRIMARY KEY, booked_on DATE NOT NULL);",
    )
    .unwrap();
    let projection = r#"
#[rf::query_row(queries(by_id(id: i64) = "SELECT booked_on FROM date_sample WHERE id = $1"))]
pub struct BookingDate;
"#;
    fs::write(consumer, projection).unwrap();

    let disabled = check(root, &[]);
    let diagnostic = String::from_utf8_lossy(&disabled.stderr);
    assert!(
        !disabled.status.success() && diagnostic.contains("chrono"),
        "expected a feature diagnostic for a DATE field: {diagnostic}"
    );

    fs::write(
        consumer,
        format!(
            "{projection}\npub fn extract(row: BookingDate) -> rf::rowframe::codec::NaiveDate {{ row.booked_on }}"
        ),
    )
    .unwrap();
    let enabled = check(root, &["--features", "chrono-codec,json-output"]);
    assert!(
        enabled.status.success(),
        "{}",
        String::from_utf8_lossy(&enabled.stderr)
    );
}

fn check_serde_option_diagnostics(root: &Path, consumer: &Path) {
    let projection = "SELECT display_name, email FROM account";
    let cases = [
        (
            "omit_null = only(missing)",
            projection,
            "unknown field `missing` in `omit_null`",
        ),
        (
            "omit_null = only(display_name, display_name)",
            projection,
            "duplicate field `display_name` in `omit_null`",
        ),
        (
            r#"rename = only(missing => "name")"#,
            projection,
            "unknown field `missing` in `rename`",
        ),
        (
            r#"rename = all(camelCase, r#email => "workEmail", email => "personalEmail")"#,
            projection,
            "duplicate field `email` in `rename`",
        ),
        (
            "rename = all(camelCase)",
            r#"SELECT email AS email_address, email AS "emailAddress" FROM account"#,
            r#"duplicate serialized field name "emailAddress""#,
        ),
        (
            r#"rename = all(camelCase, email => "displayName")"#,
            projection,
            r#"duplicate serialized field name "displayName""#,
        ),
    ];

    let mut source = String::from(CONSUMER);
    for (index, (options, sql, _)) in cases.iter().enumerate() {
        writeln!(
            source,
            "\n#[query_row(queries(all = {sql:?}), {options})]\npub struct InvalidOptions{index};"
        )
        .unwrap();
    }
    fs::write(consumer, source).unwrap();

    let invalid_options = check(root, &[]);
    let diagnostic = String::from_utf8_lossy(&invalid_options.stderr);
    assert!(!invalid_options.status.success(), "{diagnostic}");
    for (options, _, expected) in cases {
        assert!(
            diagnostic.contains(&format!("error: {expected}")),
            "expected an error for {options}: {diagnostic}"
        );
    }
}

fn check(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO"))
        .args(["check", "--offline", "--quiet", "--target-dir"])
        .arg(root.join("target"))
        .args(args)
        .current_dir(root)
        .output()
        .unwrap()
}

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("rowframe-query-{}-{nonce}", process::id()));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
