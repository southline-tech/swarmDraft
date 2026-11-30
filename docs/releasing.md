# Releasing swarmDraft (Windows installer + in-app updater)

Unsigned macOS disk images are built by the same Release workflow. See
[macOS unsigned disk image](#macos-unsigned-disk-image) and [install-macos.md](./install-macos.md).

**Windows Authenticode** on a `v*` tag uses Azure Artifact Signing in
[`.github/workflows/release.yml`](../.github/workflows/release.yml). The job selects GitHub
Environment `release` and logs in with OIDC. The account is `swarmdraft-signing`, the certificate
profile is `swarmdraft-public`, and the endpoint is `https://eus.codesigning.azure.net/`. Actions
secrets are `AZURE_CLIENT_ID`, `AZURE_TENANT_ID`, and `AZURE_SUBSCRIPTION_ID` (no client secret).
**Updater signing** is separate: Tauri minisign keys — see [updater-signing.md](./updater-signing.md).
Pull-request CI and local builds do not Authenticode-sign.

Part of [#196](https://github.com/southline-tech/swarmDraft/issues/196). SmartScreen can still warn
until the signature has reputation. Updater QA and the rest of that issue stay open.

## Version bump (before the release PR)

```sh
pnpm version:set X.Y.Z
pnpm version:check
```

Commit the four version files (and `Cargo.lock` if it changed). Open a PR; CI runs `version:check`
on Linux only.

## First release after merge

1. Merge the release-workflow PR (`Refs #196`).
2. Tag the merged commit (first shipping tag is **`v0.1.0`** while versions stay at `0.1.0`):

   ```sh
   git tag v0.1.0
   git push origin v0.1.0
   ```

3. Watch **Release** workflow (`.github/workflows/release.yml`) on the tag. The Windows job
   Authenticode-signs the NSIS and MSI bundles, signs updater artifacts with the Tauri minisign
   key, and publishes a GitHub Release with `latest.json`, `.sig` files, and `SHA256SUMS.txt`.
   Requires `TAURI_SIGNING_PRIVATE_KEY*` and the three `AZURE_*` ID secrets — see
   [updater-signing.md](./updater-signing.md).
4. On a Windows test machine, install from the Release (`swarmDraft_<version>_x64-setup.exe`) and
   run [new-draft-checklist.md](./qa/new-draft-checklist.md) (New / import / switch / resume) before
   broader smoke-test and sharing with authors.
5. Share [install-author.md](./install-author.md) for download → SmartScreen → Install → update → data.

Do **not** push a tag from a PR branch. Tags must match `pnpm version:check --tag vX.Y.Z`.

## macOS unsigned disk image

On a `v*` tag (and on a manual **workflow_dispatch** of `.github/workflows/release.yml`), the
**macOS unsigned DMG** job builds a universal `.dmg` on `macos-latest`. It does **not** use Apple
signing, notarization, or any `APPLE_*` secret. Signing and notarization stay deferred until Apple
Developer approval. Gatekeeper will warn; authors follow [install-macos.md](./install-macos.md)
(**Open anyway** / Control-click **Open**).

The job uploads the `.dmg` and `SHA256SUMS-macos.txt` as a workflow artifact named
`swarmdraft-macos-unsigned` (a fixed name, so a manual run from a branch still uploads). On a
version tag the Windows job creates the GitHub release first; this job then attaches the disk
image and does not create the release. A manual run skips the Windows job and still builds the
disk image. The Windows job still publishes NSIS, MSI, updater artifacts, and `SHA256SUMS.txt`,
and Authenticode-signs those Windows bundles on the tag.

## Out of scope on this track

- SmartScreen reputation, updater QA, and the rest of [#196](https://github.com/southline-tech/swarmDraft/issues/196)
- Pandoc bundling ([#186](https://github.com/southline-tech/swarmDraft/issues/186))
- Arm-A-Rillo sign-off beyond [new-draft-checklist.md](./qa/new-draft-checklist.md)
