//! Export or verify a PostgreSQL catalog for offline query analysis.
//!
//! Build with `postgres-catalog-cli` and set `DATABASE_URL` to an accessible
//! PostgreSQL database. The CLI uses the synchronous driver with `NoTls`.
//! For a custom transport, call [`schema_conform::postgres::export_query_catalog`]
//! with your own connected client.
//!
//! ```sh
//! schema-conform-catalog export --schema public --schema app
//! schema-conform-catalog check --schema public --schema app
//! ```
//!
//! Both commands default to the `public` schema and `db/query-catalog.json`.
//! Repeat `--schema` to select all required namespaces. Use `--output PATH` to
//! choose another file, or `export --output -` to write JSON to stdout.
//! `check` leaves the file untouched and returns a failing exit status for
//! missing or different output, connection failures and invalid arguments.

use std::env;
use std::error::Error;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use postgres::{Client, NoTls};
use schema_conform::postgres::export_query_catalog;

const USAGE: &str =
    "Usage: schema-conform-catalog <export|check> [--output PATH] [--schema NAME]...

Reads PostgreSQL using DATABASE_URL. Defaults to db/query-catalog.json and the
public schema. Export can write to stdout with --output -.";

enum Mode {
    Export,
    Check,
}

struct Command {
    mode: Mode,
    output: PathBuf,
    schemas: Vec<String>,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("schema-conform-catalog: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let Some(Command {
        mode,
        output,
        schemas,
    }) = parse_command()?
    else {
        println!("{USAGE}");
        return Ok(());
    };
    let database_url =
        env::var("DATABASE_URL").map_err(|_| "set DATABASE_URL to connect to PostgreSQL")?;
    let mut client = Client::connect(&database_url, NoTls)?;
    let schemas: Vec<_> = schemas.iter().map(String::as_str).collect();
    let snapshot = export_query_catalog(&mut client, &schemas)?;
    if matches!(mode, Mode::Export) && output == Path::new("-") {
        io::stdout().lock().write_all(snapshot.as_bytes())?;
        return Ok(());
    }
    match fs::read(&output) {
        Ok(existing) if existing == snapshot.as_bytes() => return Ok(()),
        Ok(_) if matches!(mode, Mode::Check) => {
            return Err(format!(
                "{} differs from PostgreSQL; run export to update it",
                output.display()
            )
            .into());
        }
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound && matches!(mode, Mode::Export) => {}
        Err(error) => return Err(format!("read {}: {error}", output.display()).into()),
    }
    atomic_write(&output, snapshot.as_bytes())
        .map_err(|error| format!("write {}: {error}", output.display()))?;
    Ok(())
}

fn parse_command() -> Result<Option<Command>, Box<dyn Error>> {
    let mut args = env::args_os().skip(1);
    let mode = match args.next().as_deref().and_then(std::ffi::OsStr::to_str) {
        Some("export") => Mode::Export,
        Some("check") => Mode::Check,
        Some("-h" | "--help") => return Ok(None),
        _ => return Err(USAGE.into()),
    };
    let mut output = None;
    let mut schemas = Vec::new();
    while let Some(option) = args.next() {
        match option.to_str() {
            Some("--output") if output.is_none() => {
                output = Some(PathBuf::from(
                    args.next().ok_or("--output requires a path")?,
                ));
            }
            Some("--output") => return Err("--output can be specified once".into()),
            Some("--schema") => {
                let schema = args
                    .next()
                    .and_then(|schema| schema.into_string().ok())
                    .ok_or("--schema requires a UTF-8 schema name")?;
                schemas.push(schema);
            }
            Some("-h" | "--help") => return Ok(None),
            _ => return Err(format!("unknown option {option:?}\n{USAGE}").into()),
        }
    }
    let output = output.unwrap_or_else(|| PathBuf::from("db/query-catalog.json"));
    if matches!(mode, Mode::Check) && output == Path::new("-") {
        return Err("check requires a file path".into());
    }
    if schemas.is_empty() {
        schemas.push("public".into());
    }
    Ok(Some(Command {
        mode,
        output,
        schemas,
    }))
}

fn atomic_write(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    file.write_all(bytes)?;
    match fs::metadata(path) {
        Ok(metadata) => file.as_file().set_permissions(metadata.permissions())?,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    file.as_file().sync_all()?;
    file.persist(path)?;
    Ok(())
}
