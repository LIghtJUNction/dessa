# Building and releasing

The project uses stable Rust with the 2024 edition. `Cargo.lock` is committed so
CI, installation, and releases use the same resolved dependencies.

## Verify a change

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
python3 -m unittest discover -s scripts -p 'test_*.py'
cargo package --locked
```

The CI workflow runs formatting, Clippy, package verification, and tests on Linux,
macOS, and Windows. Each platform also installs the CLI into an isolated Cargo
root and invokes its own uninstall command. Engine fixtures in the tests verify transport behavior; they
do not measure speech quality or demonstrate Dessa inference.

## Configure publishing once

In this repository, open **Settings → Secrets and variables → Actions** and add
the repository secret **`CARGO_REGISTRY_TOKEN`**. Its crates.io permissions must
permit publishing the `dessa` package. Token values belong in GitHub Secrets,
never source files, workflow inputs, or command output.

The workflow needs permission to push the version commit and tag. If branch
protection prevents Actions from pushing `main`, commit the version change through
your normal review process, then push its matching tag instead.

## Publish from GitHub Actions

Open **Actions → Release → Run workflow** on `main` and choose:

| Input | Effect |
| --- | --- |
| `none` | Publish the current version; choose this for the initial `0.1.0` release. |
| `patch` | Increment `0.1.0` to `0.1.1`. |
| `minor` | Increment `0.1.0` to `0.2.0`. |
| `major` | Increment `0.1.0` to `1.0.0`. |

The workflow checks for the registry token before changing the repository. It
updates the package version and its matching lockfile entry, runs the quality
gates, creates a version commit when needed, and atomically pushes the commit and
`vVERSION` tag. Existing tags must already point to the same commit.

The same workflow builds and tests native executables for Linux x86-64, macOS
Apple silicon, and Windows x86-64. Only after every build succeeds does it publish
to crates.io and create the GitHub Release with archives and SHA-256 files.
The manual workflow continues through publication itself, so it does not depend
on a tag push made by `GITHUB_TOKEN` triggering a second workflow.

For a tag-triggered release, the tag must match the version in `Cargo.toml`:

```sh
python3 scripts/bump_version.py patch
git add Cargo.toml Cargo.lock
git commit -m 'chore: release v0.1.1'
git tag v0.1.1
git push --atomic origin main v0.1.1
```

## Retry a failed release

Re-run the failed jobs from the existing workflow run. A version already present
on crates.io is accepted only when it is not yanked and its package checksum
matches a freshly packaged copy of the tagged source. A different package requires
a new version. Existing release assets can be replaced by the same tagged build.

## CLI installation lifecycle

`dessa update --cli` looks up the newest stable `dessa` version on crates.io,
then runs Cargo with `--locked` and the verified installation root. `dessa
uninstall --cli` delegates to Cargo for that same root. The current executable
must match a `dessa` entry in Cargo's installation receipt. Unmanaged binaries
are rejected before any removal.

For a downloaded release executable, replace or remove it using the mechanism
you used to install it. Model commands work independently of the executable's
installation method.

On Windows, lifecycle operations move the loaded executable aside and leave an
unlocked copy at Cargo's tracked filename. Cargo can then update or remove that
file and its receipts normally. A failed operation restores the original; a
successful operation schedules the retired image for deletion after process exit.
The command still waits for Cargo to finish before reporting success.

Publishing the toolkit does not release Block's model. Update the documented
upstream availability only after an official model artifact, license, and engine
integration have been verified.
