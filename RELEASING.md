# Releasing korg

A release has three parts that go out in this order: **GitHub release** (binaries, built by CI from a tag),
**crates.io** (`cargo publish`), **npm** (wrapper packages assembled from the GitHub release assets, so
`npx @archhaze24/korg` works). Afterwards push the Homebrew and Scoop files (step 6).

Nothing here runs by itself except the `Release` workflow on a tag push. Do it from a machine where you are
logged in to crates.io and npm. Replace `X.Y.Z` with the new version everywhere. For a prerelease use a SemVer
prerelease version (e.g. `0.2.0-rc.1`, tag `v0.2.0-rc.1`).

Package names: crates.io `korg-cli` (installs the binary `korg`; the plain name `korg` is taken), npm
`@archhaze24/korg` plus platform packages `@archhaze24/korg-<os>-<arch>[-musl]` (the unscoped `korg` is taken),
Homebrew `archhaze24/tap/korg`, Scoop `korg` from `archhaze24/scoop-bucket`.

The CI workflow runs only when started by hand. A push to `main` does not start a build.
The Release workflow builds packages on manual runs and publishes a GitHub release on tag pushes.

## 0. Prerequisites

- Sign in to crates.io and npm as the package maintainer. Check access to the `@archhaze24` scope.
- Install Rust, Node 18 or newer, tar, unzip, Python 3 and `gh`.
- Check access to `archhaze24/homebrew-tap` and `archhaze24/scoop-bucket`.

## 1. Prepare

1. Bump `version` in `Cargo.toml` and run `cargo check` to update `Cargo.lock`.
2. Move the `## [Unreleased]` notes into `## [X.Y.Z] - <date>` and keep an empty `## [Unreleased]` heading
   above them. Preview with `.github/scripts/release-notes.sh vX.Y.Z`.
3. Check that the README install instructions match the new release.
4. Run `cargo fmt --check`, `cargo clippy --locked --all-targets -- -D warnings`, `cargo test --locked`
   and `node --test npm/build.test.mjs` on Linux or macOS.
5. Commit as `chore(release): X.Y.Z`. Check `cargo package --list` for stray files and run
   `cargo publish --dry-run --locked` from the clean tree.
6. Push `main`. Run `gh workflow run ci.yml --ref main` and wait for CI to pass on that commit.
7. For a test build of all seven targets, run `gh workflow run release.yml --ref main`.
   Check the version and release notes locally before tagging. Manual runs skip the tag comparison.

## 2. GitHub release (binaries)

```
git tag -s vX.Y.Z -m "vX.Y.Z"
git push origin vX.Y.Z
```

The `Release` workflow first checks that the tag (without the leading `v`) equals the version in `Cargo.toml`
and that `CHANGELOG.md` has notes for it, then builds x86_64 Linux (glibc and static musl), aarch64 Linux
(glibc and static musl), x86_64/aarch64 macOS and x86_64 Windows, and creates the GitHub release `vX.Y.Z`. A tag
containing `-` is marked as a prerelease. Wait until it is green and check that the release has 14 files
(7 archives + 7 `.sha256`), each archive holding `korg[.exe]`, `LICENSE` and `README.md`. The same run renders
`korg.rb` (Homebrew) and `korg.json` (Scoop) into the workflow artifact `packaging` (not a release asset).

If a build fails, fix it, delete the tag (`git push origin :refs/tags/vX.Y.Z && git tag -d vX.Y.Z`), and tag
again. Nothing is published to crates.io/npm before this step succeeds.

## 3. crates.io

```
cargo publish
```

A published version cannot be overwritten; use `cargo yank --version X.Y.Z korg-cli` if something is badly wrong.

## 4. npm

The launcher package `@archhaze24/korg` uses `npm/launcher.js` and depends on seven platform packages
(`@archhaze24/korg-linux-x64`, `-linux-x64-musl`, `-linux-arm64`, `-linux-arm64-musl`, `-darwin-x64`,
`-darwin-arm64`, `-win32-x64`) that carry the binary in `bin/`; npm installs only the one matching the machine.

```
node npm/build.mjs vX.Y.Z            # downloads the release assets, writes npm/dist/*
cd npm/dist
for p in korg-linux-x64 korg-linux-x64-musl korg-linux-arm64 korg-linux-arm64-musl korg-darwin-x64 korg-darwin-arm64 korg-win32-x64; do
  (cd "$p" && npm publish --dry-run --access public)   # look at the file list, then repeat without --dry-run
done
(cd korg && npm publish --dry-run --access public)     # launcher LAST, otherwise installs briefly fail
```

Publish the seven platform packages first, then the launcher, all with `npm publish --access public` (scoped
packages need it). For a prerelease version (contains `-`) add `--tag next` to every `npm publish`, otherwise it
becomes `latest`.

`node npm/build.mjs vX.Y.Z --assets DIR` reads local archives. Each archive needs its matching
`.sha256` file in the same directory. Keep inputs outside `--out`. A missing checksum or failed download
leaves the previous packages in place. A successful build replaces the output directory.
Use a dedicated directory and keep the `.korg-npm-dist` marker there.

To warn users about a broken version, run `npm deprecate @archhaze24/korg@X.Y.Z "reason"`.

## 5. Verify

```
npx @archhaze24/korg@X.Y.Z --version
cargo install korg-cli --version X.Y.Z --force && korg --version
```

Then bump `main` to the next development version when you start the next cycle.

## 6. Homebrew and Scoop

Download the workflow artifact `packaging` of the release run (`gh run download <run-id> -n packaging`; or render
it yourself with `.github/scripts/render-packaging.sh vX.Y.Z`, which downloads the public `.sha256` files). Copy
`korg.rb` to `Formula/korg.rb` in `archhaze24/homebrew-tap` and `korg.json` to `bucket/korg.json` in
`archhaze24/scoop-bucket`, commit and push. Check: `brew install archhaze24/tap/korg && korg --version`,
`scoop bucket add archhaze24 https://github.com/archhaze24/scoop-bucket && scoop install korg`. Skip this for
prereleases. Templates live in `packaging/`. The formula depends on the Homebrew `opus-tools` and `rsgain`;
the Scoop manifest only prints a note, because korg also needs an rsgain preset named `opus` (see the README).

## Notes

- The macOS binaries are unsigned and not notarized; a downloaded archive may need
  `xattr -d com.apple.quarantine korg`. Installing via npm or cargo does not trigger Gatekeeper.
- The `linux-*-musl` packages carry a fully static binary; the launcher detects musl at runtime and prefers
  them there, and falls back to them when the glibc package is missing.
