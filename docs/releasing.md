# Releasing kit

Releases are GitHub releases of this repository. `kit` and `kit-gui` look for them and update
themselves (`kit self-update`, the window's banner and **Settings…**).

## One-time setup

The workflow is stored as `docs/release.workflow.yml` because the session that wrote it could not push
files under `.github/workflows/` (token without `workflow` scope). Activate it once, with an account that may:

    git mv docs/release.workflow.yml .github/workflows/release.yml

Then fix the references to `release.yml` in this repository if you like (they already use the final name).

## Stable release

1. Make sure `main` is green (CI runs `make lint` and `make test`).
2. On GitHub: **Releases → Draft a new release**, create the tag `vMAJOR.MINOR.PATCH` (e.g. `v0.2.0`),
   write the release notes (the window shows a link to them, `kit self-update check` prints the start),
   leave **Set as a pre-release** unchecked, **Publish release**.
3. `release.yml` runs: tests, release build, `kit-<version>-<arch>-linux.tar.gz` plus its `.sha256`,
   attached to the release. Wait for it; until the files are there nobody is offered the release.

## Beta (pre-release)

Same steps, with a tag `vMAJOR.MINOR.PATCH-beta.N` (e.g. `v0.3.0-beta.1`) and **Set as a pre-release**
checked. The workflow refuses a mismatch (a `-suffix` tag that is not a pre-release, or the other way round).

* Stable users never see it. Beta users (**Settings… → Also offer beta versions**, or
  `kit self-update channel beta`) get it as an update, marked "(beta)".
* The final `v0.3.0` is newer than every `v0.3.0-beta.N`, so beta users move on to it by themselves.
* Several betas: count `-beta.1`, `-beta.2`, ... (`beta.10` is newer than `beta.9`).
* Turning beta off does not downgrade. To go back, install the older release by hand.

## How it fits together

* The version is the tag: `release.yml` sets `KIT_RELEASE_VERSION` for the build, so there is no
  version commit. A build without it (`cargo build`) reports `Cargo.toml`'s version, which is only a
  fallback for development.
* `selfupdate::check` reads `GET /repos/TetrisIQ/blackout-tool/releases` (pre-releases included, drafts
  not). The release's own pre-release flag decides the channel; the tag decides the order. A release
  without a file for this machine's architecture, or whose tag is not a version, is skipped.
* `selfupdate::install` downloads the archive, checks its SHA-256 against the `.sha256` asset, unpacks
  only `kit` and `kit-gui`, runs the new `kit --version` (it must report the release's version), and
  only then renames the files over the old ones (`kit`, and `kit-gui` when it sits next to it). A failure
  before that changes nothing. The running window keeps working; **Restart now** starts the new one.
* If the folder is not writable (a package manager put kit there) the update is refused with that
  reason; use the package manager instead.
* Files: `kit-<version>-<arch>-linux.tar.gz` (`kit` and `kit-gui` at the top level) and the same name
  plus `.sha256`. Only the architecture of the runner is built (x86_64); another one needs another
  build job.
* The channel is stored in `<config>/kit/settings.json` (`{"beta": true}`).

## Not covered

* Catalog releases (`blackout-tool-catalog`, `blackout-games`) are separate: `kit catalog update`
  always uses their latest non-pre-release.
* The first release that contains the updater has to be installed by hand; older builds cannot update.
* No signature beyond the SHA-256 from the same release (the same trust as the catalogs). A signed
  release is a Phase 12 topic.
