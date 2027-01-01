# Checking a download

**Is it whole?** `SHA256SUMS`, in each release, lists the SHA-256 of every
file: `sha256sum -c --ignore-missing SHA256SUMS`. It comes from the same place
as the files, so it does not say who made them.

**Who built it?** Every file has a build attestation (GitHub artifact
attestations: SLSA provenance, signed through Sigstore with the identity of
the workflow's run). With the [GitHub CLI](https://cli.github.com), signed in:

    gh attestation verify anyway-clock-<version>-<target>.tar.gz \
      --repo Anyway-Audio/anyway-clock \
      --signer-workflow Anyway-Audio/anyway-clock/.github/workflows/release.yml \
      --source-ref refs/tags/v<version> \
      --deny-self-hosted-runners

It passes only if `.github/workflows/release.yml` of this repository built that
very file, for the tag `v<version>`, on a runner of GitHub's. The same line
checks `SHA256SUMS`. It does not show that the tag's commit is on `main`. That
is:

    gh api repos/Anyway-Audio/anyway-clock/compare/main...v<version> --jq .status    # "behind" or "identical"

**What is still trusted:** GitHub and its runners, Sigstore, `gh`, whoever can
change `main` or push a `v*` tag, and what the build is made from: the crates
in `Cargo.lock` (by checksum), the pinned Rust toolchain and the runner images.
What provisioning installs beside it (linuxptp, chrony, the patched igc) is
Debian's and the TimeHAT project's.
