# Releasing the workspace

Use current stable Cargo for release commands. The four crates ship together
under one version and one annotated tag, such as `v0.1.0`. The
benchmark workspace is separate. A push, tag or GitHub Release alone cannot
publish these crates.

## Review the release

1. Update all four package versions and their internal dependency requirements.
   Keep the exact `rowframe_query_macros` dependency in sync with `rowframe_query`.
   Refresh `Cargo.lock`, review the dependency changes and date the release in
   [CHANGELOG.md](CHANGELOG.md).
2. Merge the reviewed change to `main`. Wait for successful push runs of
   `ci.yml`, `postgres.yml`, `adapters.yml` and `benchmarks.yml` at that exact
   commit. Re-run a failed push check from its original run if a transient
   error clears.
3. In **Actions → Release crates → Run workflow**, select `main`, enter the
   version without `v` and paste the full reviewed commit ID. Leave **Publish**
   unchecked. The workflow checks the commit, versions and test runs, then runs
   `cargo publish --workspace --locked --registry crates-io --dry-run`.
4. Inspect the packaged file lists with `cargo package --workspace --list --locked`
   in a clean checkout of that commit. Confirm the licenses, PostgreSQL notice,
   READMEs and example inputs are included. Only after release approval,
   create the annotated `vX.Y.Z` tag at that commit and push just that tag.
   Protect release tags against modification and deletion.

## First publication

[Trusted Publishing needs an existing crate](https://blog.rust-lang.org/2025/07/11/crates-io-development-update-2025-07/).
For the first release, verify the maintainer's crates.io email and check all
four crate names. Use a short-lived local crates.io token scoped to creating the
intended crates. Use Cargo's credential provider and keep the token out of
shell history, CI and the repository.

From the clean, reviewed tag, confirm `git rev-parse HEAD` matches the dry run,
then run `cargo publish --workspace --locked --registry crates-io` to **upload**
all four packages. Revoke the bootstrap token afterwards.

## Subsequent releases

Set up the following once, before enabling uploads.

- Protect `main`, including workflow changes. Create the
  [GitHub environment](https://docs.github.com/en/actions/how-tos/deploy/configure-and-manage-deployments/manage-environments)
  `crates-io`. Allow only the `main` branch to deploy and configure required
  reviewers. Set the **environment** variable `CRATES_IO_PUBLISH` to
  `enabled` only once these protections are in place.
- In each crate's settings, add the [trusted publisher](https://crates.io/docs/trusted-publishing)
  for GitHub repository `h-i-v-e/rowframe`, workflow `release.yml` and
  environment `crates-io`. No long-lived registry secret is needed in GitHub.

Repeat the release review above. Dispatch **Release crates** on `main` with
the same version and SHA and check **Publish**. Before approving the deployment,
verify the tag, commit and preflight result. The deployment rechecks the tag
and uploads from that SHA with a short-lived token. If `main` advanced before
dispatch, stop and review the new candidate.

## Verify or recover

Check the version and source commit for each crate on crates.io, verify its
docs.rs build, and compile a fresh application against the registry versions.
Create GitHub release notes from the changelog once all four are available.

Publishing is **not atomic**. If a command fails or times out, check which
uploads actually reached crates.io and wait for indexing. Published versions
cannot be overwritten. Do not move the tag. For a partial release, compare
the published packages' `.cargo_vcs_info.json` revisions with the reviewed
commit and verify ownership. From that same checkout, dry-run and publish only
the missing packages with a scoped local credential and `-p NAME`, in order.
Publish `rowframe` and `schema_conform` before `rowframe_query_macros`, then
`rowframe_query`. Wait for each dependency to appear in the index. If the
source needs a fix, prepare and review a new version instead.
