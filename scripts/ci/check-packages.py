"""Check the files users receive after cargo package --locked --workspace."""

import json
import subprocess
import tarfile
import tomllib
from pathlib import Path


REQUIRED = {
    "rowframe": ["examples/borrowed_rows.rs", "GUIDE.md"],
    "rowframe_query": [
        "src/guide.md",
        "examples/checked_query.rs",
        "examples/db/schema.sql",
        "examples/db/queries/account_by_id.sql",
        "examples/db/queries/account_projection.sql",
    ],
    "rowframe_query_macros": [],
    "schema_conform": [
        "src/guide.md",
        "src/query/postgres/catalog/COPYRIGHT",
        "examples/reconcile_sqlite.rs",
    ],
}


def check_archive(package, target):
    name = package["name"]
    prefix = f"{name}-{package['version']}"
    root = Path(package["manifest_path"]).parent
    with tarfile.open(target / f"{prefix}.crate") as archive:
        for path in ["LICENSE", "README.md", *REQUIRED[name]]:
            contents = archive.extractfile(f"{prefix}/{path}").read()
            if contents != (root / path).read_bytes():
                raise ValueError(f"{name} has unexpected contents for {path}")

        if name == "schema_conform" and any("parking_v60" in path for path in archive.getnames()):
            raise ValueError("The application-specific replay belongs in the repository only")

        manifest = tomllib.load(archive.extractfile(f"{prefix}/Cargo.toml"))
        for key in ("name", "version", "license", "repository", "rust-version"):
            expected = package[key.replace("-", "_")]
            if not expected or manifest["package"].get(key) != expected:
                raise ValueError(f"Invalid {key} in {name}")

        if name == "rowframe_query":
            macros = manifest["dependencies"]["rowframe_query_macros"]
            if macros["version"] != "=" + package["version"]:
                raise ValueError("The query crate must pin the matching macro version")
    print(f"Verified {prefix}.crate")


def main():
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--format-version=1", "--locked", "--no-deps"]
    ))
    packages = metadata["packages"]
    if {package["name"] for package in packages} != REQUIRED.keys():
        raise ValueError("Check the list of publishable crates")
    for package in packages:
        check_archive(package, Path(metadata["target_directory"]) / "package")


if __name__ == "__main__":
    main()
