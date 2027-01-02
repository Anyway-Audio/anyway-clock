# Releasing

A release is the files `release.yml` makes, and the crates `anyway-ntp` and
`anyway-clock-core` on crates.io (`publish.yml`). Which crates, and their
order, `scripts/workspace-crates.py order` reads from the manifests.

1. On a branch: the version in `Cargo.toml` (`[workspace.package]`),
   the same number where `anyway-clock-core` requires `anyway-ntp`,
   `cargo update -w`, and the CHANGELOG's Unreleased part under
   `## <version>`. All other `Cargo.lock` changes are batches of their own.
2. Pull request, CI green, merged to `main`.
3. The dry run, on that very commit: Actions, Release, "Run workflow" on
   `main`. Every job must be green ("GitHub release" is skipped). Try the
   arm64 archive of the run on a Pi that leads nothing: docs/installing.md from
   step 2 on. And the crates' dry run, before the tag exists:
   `gh workflow run publish.yml -f tag=v<version> -f dry_run=true -f ref=<the commit's full id>`.
4. Only then the tag, signed and annotated, on that commit:
   `git tag -s v<version> -m "Anyway Clock <version>"`, and push it. The
   workflow builds again, attests the files and creates the release (a
   pre-release while the version has a pre-release part).
5. Check one file as [verifying-downloads.md](verifying-downloads.md) says.
6. The crates: `gh workflow run publish.yml -f tag=v<version> -f dry_run=false`.
   The owner approves the `release` environment once. A run that failed part
   of the way is started again with the same tag and does what is left. When
   every crate left is a new name, this step is not needed: go to the next part.

A release is never changed after it is out: what is wrong goes into the next.

## A new crate's first version

crates.io gives a trusted publisher only to a crate that exists, so the run
leaves new names out and its summary ends with one command. The owner runs
it at the tag, with a crates.io token whose only scope is `publish-new`:

    git fetch --tags && git checkout v<version>
    cargo publish --locked -p anyway-ntp -p anyway-clock-core

Cargo publishes them in dependency order. Then the trusted publisher of each
(below) is added and the token revoked. A published version can be yanked,
never deleted or replaced.

## Owner set-up (once)

On crates.io, for each crate: Settings, Trusted Publishing, Add, GitHub:

| Field | Value |
|---|---|
| Repository owner | `Anyway-Audio` |
| Repository name | `anyway-clock` |
| Workflow filename | `publish.yml` |
| Environment | `release` |

On GitHub: the environment `release`, with the owner as required reviewer and
`main` as its only branch (the run is started on `main`, and given the tag).

Two rulesets for the tags `v*`: one that stops them being moved or deleted
(active), and one that lets only the owner create them.
