use std::{
    collections::VecDeque,
    path::Path,
    sync::{Arc, Mutex, PoisonError},
};

use proc_macro2::TokenStream;
use schema_conform::Schema;
use syn::Result;

use crate::input::{LoadedSql, SchemaInput, SchemaSource};

use super::types::EXTENSIONS;

const CACHE_CAPACITY: usize = 8;
static CACHE: Mutex<VecDeque<ParsedSchema>> = Mutex::new(VecDeque::new());

#[derive(Clone, Copy, PartialEq, Eq)]
enum Format {
    Sql,
    Catalog,
}

struct ParsedSchema {
    format: Format,
    text: String,
    external: Vec<String>,
    schema: Arc<Schema>,
}

pub(super) fn load(
    source: &SchemaSource,
    root: &Path,
    external: &[&str],
) -> Result<(Arc<Schema>, TokenStream)> {
    let (format, source) = match source.load(root)? {
        SchemaInput::Sql(source) => (Format::Sql, source),
        SchemaInput::Catalog(source) => (Format::Catalog, source),
    };
    // Even a cache hit must track the file selected by this invocation.
    let tracking = source.tracking();
    Ok((parse(format, source, external)?, tracking))
}

fn parse(format: Format, source: LoadedSql<'_>, external: &[&str]) -> Result<Arc<Schema>> {
    if let Some(schema) = lookup(
        &mut CACHE.lock().unwrap_or_else(PoisonError::into_inner),
        format,
        &source.text,
        external,
    ) {
        return Ok(schema);
    }

    let parsed = match format {
        Format::Sql => Schema::parse_postgres_for_queries(&source.text, external, EXTENSIONS),
        Format::Catalog => Schema::from_postgres_catalog(&source.text),
    };
    let schema = Arc::new(parsed.map_err(|error| source.error(error))?);

    let mut cache = CACHE.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(existing) = lookup(&mut cache, format, &source.text, external) {
        return Ok(existing);
    }
    if cache.len() == CACHE_CAPACITY {
        cache.pop_back();
    }
    cache.push_front(ParsedSchema {
        format,
        text: source.text,
        external: external.iter().map(|&name| name.to_owned()).collect(),
        schema: Arc::clone(&schema),
    });
    Ok(schema)
}

fn lookup(
    cache: &mut VecDeque<ParsedSchema>,
    format: Format,
    text: &str,
    external: &[&str],
) -> Option<Arc<Schema>> {
    let index = cache.iter().position(|entry| {
        entry.format == format && entry.external == external && entry.text == text
    })?;
    let entry = cache.remove(index)?;
    let schema = Arc::clone(&entry.schema);
    cache.push_front(entry);
    Some(schema)
}
