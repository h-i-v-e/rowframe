"""Translate the schema-only public dump of the V60 replay and compare catalogs."""

import argparse
from collections import Counter, defaultdict
import hashlib
from pathlib import Path
import re
import sys


HEADER = re.compile(r"^--\n-- Name: (.*?); Type: (.*?); Schema: (.*?); Owner: .*?\n--\n", re.M)
FOOTER = re.compile(r"^--\n-- PostgreSQL database dump complete\n--$", re.M)
TABLE_PREAMBLE = "\n\nSET default_tablespace = '';\n\nSET default_table_access_method = heap;"
IDENT = r'(?:[a-z_][a-z_0-9]*|"(?:[^"]|"")+")'
QUALIFIED = rf"{IDENT}\.{IDENT}"
KINDS = {
    "CHECK CONSTRAINT", "CONSTRAINT", "DEFAULT", "FK CONSTRAINT", "FUNCTION",
    "INDEX", "SCHEMA", "SEQUENCE", "SEQUENCE OWNED BY", "TABLE", "TRIGGER", "TYPE",
}


def dump_objects(path):
    dump = path.read_text(encoding="utf-8")
    headers = list(HEADER.finditer(dump))
    footer = FOOTER.search(dump)
    if not headers or footer is None:
        raise ValueError("expected a plain pg_dump schema-only file")

    objects = {}
    ends = [match.start() for match in headers[1:]] + [footer.start()]
    for header, end in zip(headers, ends, strict=True):
        name, kind, schema = header.groups()
        key = (kind, schema, name)
        if key in objects or kind not in KINDS:
            raise ValueError(f"duplicate or unsupported dump object kind: {kind}")
        declaration = dump[header.end():end].strip()
        objects[key] = declaration.removesuffix(TABLE_PREAMBLE)
    return objects


def match(pattern, declaration, kind):
    result = re.fullmatch(pattern, declaration, re.S)
    if result is None:
        raise ValueError(f"unsupported {kind} shape in schema dump")
    return result.groups()


def serial_columns(objects):
    sequences = {}
    ownership = {}
    defaults = {}
    for (kind, _, _), declaration in objects.items():
        if kind == "SEQUENCE":
            sequence, data_type = match(
                rf"CREATE SEQUENCE ({QUALIFIED})\n(?:    AS (smallint|integer|bigint)\n)?"
                r"    START WITH 1\n    INCREMENT BY 1\n    NO MINVALUE\n"
                r"    NO MAXVALUE\n    CACHE 1;",
                declaration, kind,
            )
            if sequence in sequences:
                raise ValueError("duplicate sequence declaration")
            sequences[sequence] = data_type or "bigint"
        elif kind == "SEQUENCE OWNED BY":
            sequence, table, column = match(
                rf"ALTER SEQUENCE ({QUALIFIED}) OWNED BY ({QUALIFIED})\.({IDENT});",
                declaration, kind,
            )
            if sequence in ownership:
                raise ValueError("duplicate sequence ownership declaration")
            ownership[sequence] = (table, column)
        elif kind == "DEFAULT":
            table, column, sequence = match(
                rf"ALTER TABLE ONLY ({QUALIFIED}) ALTER COLUMN ({IDENT}) "
                rf"SET DEFAULT nextval\('({QUALIFIED})'::regclass\);",
                declaration, kind,
            )
            if sequence in defaults:
                raise ValueError("multiple defaults refer to the same sequence")
            defaults[sequence] = (table, column)
    if ownership != defaults or sequences.keys() != ownership.keys():
        raise ValueError("sequences must have their matching serial ownership and default")

    columns = defaultdict(dict)
    for sequence, (table, column) in ownership.items():
        if column in columns[table]:
            raise ValueError("multiple owned sequences for one table column")
        columns[table][column] = sequences[sequence]
    return columns


def write_declarations(objects, output):
    counts = Counter(kind for kind, _, _ in objects)
    if counts["TABLE"] != 116 or counts["SCHEMA"] != 1:
        raise ValueError("expected the public schema and 116 V60 application tables")
    serial = serial_columns(objects)
    constraints = defaultdict(list)
    deferred_checks = []
    for (kind, _, _), declaration in objects.items():
        if kind in {"CONSTRAINT", "FK CONSTRAINT"}:
            table, constraint = match(
                rf"ALTER TABLE ONLY ({QUALIFIED})\n    ADD (CONSTRAINT .+);",
                declaration, kind,
            )
            constraints[table].append(constraint)
        elif kind == "CHECK CONSTRAINT":
            deferred_checks.append(declaration)

    statements = ["CREATE SCHEMA public;"]
    statements.extend(sql for (kind, _, _), sql in objects.items() if kind == "TYPE")
    serial_names = {"smallint": "smallserial", "integer": "serial", "bigint": "bigserial"}
    for (kind, _, _), declaration in objects.items():
        if kind != "TABLE":
            continue
        table, body = match(rf"CREATE TABLE ({QUALIFIED}) \(\n(.+)\n\);", declaration, kind)
        for column, data_type in serial.pop(table, {}).items():
            body, replaced = re.subn(
                rf"^    {re.escape(column)} {data_type}( NOT NULL)(,?)$",
                lambda found: f"    {column} {serial_names[data_type]}{found[1]}{found[2]}",
                body, flags=re.M,
            )
            if replaced != 1:
                raise ValueError("serial ownership did not match a table column")
        additions = constraints.pop(table, [])
        if additions:
            body += ",\n    " + ",\n    ".join(additions)
        statements.append(f"CREATE TABLE {table} (\n{body}\n);")
    if constraints or serial:
        raise ValueError("a constraint or sequence has no declared owner table")

    statements.extend(deferred_checks)
    for selected in ("INDEX", "FUNCTION", "TRIGGER"):
        statements.extend(sql for (kind, _, _), sql in objects.items() if kind == selected)
    output.write_text("\n\n".join(statements) + "\n", encoding="utf-8")


def fingerprint(objects):
    digest = hashlib.sha256()
    for key, declaration in sorted(objects.items()):
        digest.update(("\0".join((*key, declaration)) + "\0").encode())
    return digest.hexdigest()


def compare(reference, candidate):
    missing = reference.keys() - candidate.keys()
    extra = candidate.keys() - reference.keys()
    changed = {key for key in reference.keys() & candidate.keys() if reference[key] != candidate[key]}
    if missing or extra or changed:
        for label, keys in (("missing", missing), ("extra", extra), ("changed", changed)):
            if keys:
                kinds = Counter(kind for kind, _, _ in keys)
                print(f"{len(keys)} {label} objects by kind: {dict(sorted(kinds.items()))}", file=sys.stderr)
        return 1
    print(f"Catalog fingerprints match for {len(reference)} objects ({fingerprint(reference)})")
    return 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("operation", choices=("declare", "compare"))
    parser.add_argument("reference", type=Path)
    parser.add_argument("output_or_candidate", type=Path)
    args = parser.parse_args()
    reference = dump_objects(args.reference)
    if args.operation == "declare":
        write_declarations(reference, args.output_or_candidate)
        return 0
    return compare(reference, dump_objects(args.output_or_candidate))


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (OSError, ValueError) as error:
        sys.exit(str(error))
