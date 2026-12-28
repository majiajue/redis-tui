# Release Redis TUI

## Build a candidate

Run the commands from the repository root with GitHub CLI and Python 3.11 or later.

Create a Git tag that matches the Rust package version, such as `v1.36.0`. Pushing the tag starts [Prepare release assets](../.github/workflows/release.yml). To rebuild an existing tag, use `gh workflow run release.yml --ref v1.36.0`.

The workflow runs the Redis integration tests and the macOS, Linux, and Windows package checks. When every job succeeds, it uploads `redis-tui-v1.36.0-release-assets` to the workflow run. The bundle contains the macOS universal ZIP, Linux x86-64 and ARM64 archives, Windows x64 ZIP, the legacy PowerShell ZIP, and `SHA256SUMS`.

```bash
gh run download RUN_ID --name redis-tui-v1.36.0-release-assets --dir release-assets
(cd release-assets && shasum -a 256 -c SHA256SUMS)
```

## Notarize the macOS download

The workflow builds a locally signed macOS ZIP. For a release intended to open through Gatekeeper, rebuild from the tagged source on a Mac with a **Developer ID Application** certificate and a `notarytool` profile stored in Keychain. The packaging script waits for Apple to accept the submission, attaches the ticket to the app, and verifies it before archiving the final ZIP. [Apple notarization guide](https://developer.apple.com/documentation/security/customizing-the-notarization-workflow)

```bash
MACOS_SIGN_IDENTITY="Developer ID Application: Your Name (TEAM_ID)" \
MACOS_NOTARY_PROFILE="redis-tui" \
bash rust-preview/macos/package.sh rust-preview/target/macos-notarized
```

Use the usual macOS package verifier on the new ZIP. To update the release bundle and its checksums, download the same workflow run's platform artifacts, replace the macOS ZIP and checksum, then assemble the bundle again.

```bash
gh run download RUN_ID --pattern 'redis-tui-*-test' --dir verified
cp rust-preview/target/macos-notarized/Redis-TUI-*.zip* verified/redis-tui-macos-universal-test/
python3 -B rust-preview/release_assets.py v1.36.0 --artifacts verified --output release-ready
(cd release-ready && shasum -a 256 -c SHA256SUMS)
```

## Prepare the GitHub Release draft

Upload the reviewed release bundle to a draft. If you rebuilt the notarized bundle, substitute `release-ready/*` for `release-assets/*` below. Include the platform downloads and describe any signing limitations in the release notes. The workflow only prepares and verifies artifacts.

```bash
gh release create v1.36.0 --verify-tag --draft --generate-notes release-assets/*
```

Review the draft and check that the listed downloads match `SHA256SUMS` before publishing. [GitHub CLI release documentation](https://cli.github.com/manual/gh_release_create)
