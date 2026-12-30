# Cutting a release

Releases are tag-triggered and CI-built. A `v*` tag push runs
`.github/workflows/release.yml`, which builds the X4, X3, X4 Pro, and Sticky boards,
**creates the GitHub release itself**, uploads eleven assets
(`firmware-x4.bin`, `firmware-x3.bin`, `firmware-x4-pro.bin`, `update.bin`,
`update-x3.bin`, `update-x4-pro.bin`, `FWUPDATE.BIN`, `FWUPDX3.BIN`,
`FWUPDX4P.BIN`, `firmware-sticky.bin`, `FWUPDSTK.BIN`), and then
dispatches the Pages
deploy. The Pages build downloads the firmware of the release the site's
Version label names, not whichever release is Latest. A push that changes the
site before that release exists (the `Prepare` commit) builds but does not
deploy, and the release workflow's dispatch deploys it once it does.
So **no populated release ⇒ no site deploy**: on a push a missing release
skips the deploy, and on the release workflow's dispatch a missing release
fails Pages with "release not found". An empty release fails either way.

## Versioning rules

- Bare semver, continuing the shared line with upstream MarigoldOS (this fork's
  first release was v0.4.0 after upstream's v0.3.2). Never reset to v0.1.0.
- The tag, `fw-c3`'s and `fw-s3`'s crate versions, and the site's version label must agree. The
  app descriptor's `version` stamp comes from `env!("CARGO_PKG_VERSION")` in
  `fw-c3/src/main.rs` and `fw-s3/src/main.rs`, so a tag that doesn't match the crate versions ships a lying
  stamp. The release workflow checks this before it builds: it refuses a run
  from anything but a tag, and a tag that disagrees with `fw-c3/Cargo.toml`, `fw-s3/Cargo.toml`, or
  with the site's Version label. Pages checks the label too: a dispatch whose
  `release_tag` the checked-out page does not name fails rather than serving
  one version's firmware under another's label.

## Procedure

1. Start on `main`, synced, clean tree. Ensure the pinned S3 toolchain is
   installed (`tools/setup-s3.sh`), as `tools/prepare-release.sh` requires
   `target/toolchains/export-esp.sh` and exits before bumping versions if it is
   missing.
2. Run `tools/prepare-release.sh <version>` (e.g. `0.5.0`). It syncs
   `fw-c3/Cargo.toml` and `fw-s3/Cargo.toml`, refreshes `Cargo.lock` and
   `fw-s3/Cargo.lock`, builds all four boards (X4, X3, X4 Pro, and Sticky), measures the
   real sizes, updates the site's Version/Size/release-notes labels, and
   verifies the descriptor stamps in the built ELF. It changes files only —
   no commit, no push, no tag.
3. Review the diff, commit as `Prepare v<version> release`. **Stop here and
   hand off: the maintainer pushes, tags, and pushes the tag.** Agents don't
   push or tag without an explicit go-ahead.
4. `git tag v<version> && git push origin v<version>` (maintainer). The tag
   push does everything else.

**Never pre-create the GitHub release** — not in the UI, not with
`gh release create`. The workflow's own `gh release create` fails on "a release
with the same tag name already exists", leaving an assetless release that also
blocks Pages. If notes beyond the workflow's generic line are wanted, add them
*after* CI publishes: `gh release edit v<version> --notes '...'`.

## Verify after CI finishes

```sh
# all eleven assets present, with sizes
gh release view v<version> --json assets -q '.assets[] | .name + " " + (.size|tostring) + "B"'

# the published binaries really carry the stamps -- descriptor fields read out
# and compared exactly, the way prepare-release.sh checks the images it builds.
# A `strings | grep` over the whole binary is not equivalent: the superseded
# `CalendulaOS X4 u1 (MarigoldOS)` contains a substring that any loose identity
# pattern accepts, so a stale artifact would pass. Every board is checked, and
# every mismatch exits non-zero -- this is meant to be chained, not eyeballed.
# The tag is named explicitly rather than using `latest`, which moves. Both
# sides of the comparison come from `v<version>`: the expected identity is read
# out of the tagged `ota.rs`, not the working tree, so the check is self-
# contained. Reading the tree instead would fail a valid older release once
# `main` moves the identity on (a v0.5.0 built as `u1 (MarigoldOS)` re-checked
# from a `u2` tree), and would compare against the wrong expected value from a
# stale checkout. Needs the tag locally: `git fetch --tags` first.
desc_field() { # <image> <byte offset> <field width> -- as prepare-release.sh
  local raw
  raw=$(dd if="$1" bs=1 skip="$2" count="$3" 2>/dev/null | tr '\000' '\n')
  printf '%s' "${raw%%$'\n'*}"  # cut at the first NUL here rather than piping
}                               # to `head`, which can SIGPIPE `tr` under pipefail
check_asset() { # <asset> <identity const>
  local want ver id
  want=$(git show "v<version>:proto/src/ota.rs" |
    sed -n "s/^pub const $2: &str = \"\(.*\)\";\$/\1/p")
  [ -n "$want" ] || { echo "error: could not read $2 at v<version>" >&2; return 1; }
  curl -fsSL "https://github.com/chongfun/calendula-os/releases/download/v<version>/$1" \
    -o "/tmp/$1" || { echo "error: $1 not published under v<version>" >&2; return 1; }
  ver=$(desc_field "/tmp/$1" 48 32)
  id=$(desc_field  "/tmp/$1" 80 32)
  [ "$ver" = "<version>" ] || { echo "error: $1 carries version '$ver'" >&2; return 1; }
  [ "$id" = "$want" ] || {
    echo "error: $1 carries identity '$id', expected '$want'" >&2; return 1; }
  echo "==> $1: v$ver, $id"
}
check_asset firmware-x4.bin IDENTITY_X4 && check_asset firmware-x3.bin IDENTITY_X3 && check_asset firmware-x4-pro.bin IDENTITY_X4_PRO && check_asset firmware-sticky.bin IDENTITY_STICKY

# Pages deployed and serves the firmware it embedded
curl -sI https://chongfun.github.io/calendula-os/firmware-x4.bin | grep -i "HTTP/\|content-length"
```

The Pages `content-length` must match the release asset's size, and the site's
displayed version label must match the tag (prepare-release.sh set it before
the tag was cut).

## Recovery: release exists but is empty

This is the pre-created-release collision (or a partial upload). Fix:

```sh
gh release view v<version> --json body -q .body   # save any hand-written notes first
gh release delete v<version> --yes                # deletes the release, KEEPS the tag
gh run rerun <failed-run-id> --failed             # re-runs the release job from the tag
gh release edit v<version> --notes '...'          # restore the saved notes
```

Rerunning re-executes the whole job (build + create + upload) from the tagged
ref, so the binaries stay CI-built.
