# Releasing

The crates are not published; a release is the files `release.yml` makes.

1. On a branch: the version in `Cargo.toml` (`[workspace.package]`),
   `cargo update -w`, and the CHANGELOG's Unreleased part under
   `## <version>`. All other `Cargo.lock` changes are batches of their own.
2. Pull request, CI green, merged to `main`.
3. The dry run, on that very commit: Actions, Release, "Run workflow" on
   `main`. Every job must be green ("GitHub release" is skipped). Try the
   arm64 archive of the run on a Pi that leads nothing: docs/installing.md from
   step 2 on.
4. Only then the tag, signed and annotated, on that commit:
   `git tag -s v<version> -m "Anyway Clock <version>"`, and push it. The
   workflow builds again, attests the files and creates the release (a
   pre-release while the version has a pre-release part).
5. Check one file as [verifying-downloads.md](verifying-downloads.md) says.

A release is never changed after it is out: what is wrong goes into the next.

Once, before the first release: a ruleset for the tags `v*` that lets only
the owner create, move or delete them, as in the other Anyway repositories.
