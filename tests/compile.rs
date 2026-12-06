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
            "[package]\nname = \"query-consumer\"\nversion = \"0.0.0\"\nedition = \"2024\"\n\
             [dependencies]\nrowframe-query = {{ path = {:?} }}\n",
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

    let first = check(root);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );

    fs::write(&named_by_id, NAMED_BY_ID.replace(":id", ":unknown")).unwrap();
    let missing_field = check(root);
    let diagnostic = String::from_utf8_lossy(&missing_field.stderr);
    assert!(
        !missing_field.status.success()
            && diagnostic.contains("no field")
            && diagnostic.contains("unknown"),
        "expected an unknown-field error after editing the named SQL file: {diagnostic}"
    );

    fs::write(&named_by_id, "SELECT id FROM account WHERE :id IS NULL").unwrap();
    let unknown_type = check(root);
    let diagnostic = String::from_utf8_lossy(&unknown_type.stderr);
    assert!(
        !unknown_type.status.success() && diagnostic.contains(":id") && diagnostic.contains("cast"),
        "expected a cast hint for an unresolved named parameter: {diagnostic}"
    );

    fs::write(&named_by_id, NAMED_BY_ID).unwrap();
    fs::write(&consumer, CONSUMER.replace("pub id: i64", "pub id: i32")).unwrap();
    let wrong_field_type = check(root);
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
    let reordered = check(root);
    let diagnostic = String::from_utf8_lossy(&reordered.stderr);
    assert!(
        !reordered.status.success()
            && diagnostic.contains("by_id")
            && diagnostic.contains("same result column names and order"),
        "expected a projection error for the changed SQL file: {diagnostic}"
    );

    fs::write(&by_id, BY_ID).unwrap();
    let restored = check(root);
    assert!(
        restored.status.success(),
        "{}",
        String::from_utf8_lossy(&restored.stderr)
    );

    fs::write(&schema, SCHEMA.replace("email TEXT NOT NULL", "email TEXT")).unwrap();
    let nullable = check(root);
    let diagnostic = String::from_utf8_lossy(&nullable.stderr);
    assert!(
        !nullable.status.success()
            && diagnostic.contains("mismatched types")
            && diagnostic.contains("Option<&str>"),
        "expected an inferred type error for the changed default schema: {diagnostic}"
    );

    fs::write(&schema, SCHEMA.replace("PRIMARY KEY", "NOT NULL")).unwrap();
    let without_key = check(root);
    let diagnostic = String::from_utf8_lossy(&without_key.stderr);
    assert!(
        !without_key.status.success()
            && diagnostic.contains("mismatched types")
            && diagnostic.contains("TypedResponse"),
        "expected the lookup to lose its optional result after removing the key: {diagnostic}"
    );
}

fn check(root: &Path) -> Output {
    Command::new(env!("CARGO"))
        .args(["check", "--offline", "--quiet", "--target-dir"])
        .arg(root.join("target"))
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
