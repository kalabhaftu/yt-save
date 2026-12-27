# Release inventory

The Windows release workflow runs installer smoke tests before publishing.
It generates `SBOM.cdx.json` in CycloneDX 1.5 JSON format from the locked,
Windows-filtered Cargo dependency graph and the actual staged runtime files.
The Cargo graph includes build and development dependencies and can contain
packages not linked into the final executable. The inventory does not
exhaustively enumerate dependencies embedded inside upstream executables.

`release-metadata.json` records the version, tag, source commit, workflow run,
target, and hashes and sizes of the installers, SBOM and notices.
`SHA256SUMS.txt` covers those files and the release metadata. Installer
hashes are calculated after any configured signing. The release workflow does
not currently provide a publisher certificate or a signed provenance
attestation. Checksums establish file integrity against the published
manifest and do not independently authenticate the publisher.

The inventory generator requires Python 3.11 or later, Cargo, a completed
Windows package stage and the final installers. Run it from the repository
root with `python scripts/release_metadata.py --stage target/package --output
dist/<version> --tag v<version>`. The output directory must already contain
the two installers named in `branding.json`. Keep the stage from the same
build as those installers.
