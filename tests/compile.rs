use std::fs;
use std::path::{Path, PathBuf};
use std::process::{self, Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

const SCHEMA: &str = include_str!("fixtures/schema.sql");
const BY_ID: &str = include_str!("fixtures/by_id.sql");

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
    fs::write(
        root.join("src/lib.rs"),
        include_str!("fixtures/consumer.rs"),
    )
    .unwrap();
    let schema = root.join("db/schema.sql");
    let by_id = root.join("db/by_id.sql");
    fs::write(&schema, SCHEMA).unwrap();
    fs::write(&by_id, BY_ID).unwrap();

    let first = check(root);
    assert!(
        first.status.success(),
        "{}",
        String::from_utf8_lossy(&first.stderr)
    );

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
