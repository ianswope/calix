# Release and packaging checklist

The order matters: several packaging artifacts reference the tag, so they can
only be finished once the tag exists and is immutable.

## 1. Cut the release

1. Bump `version` in `Cargo.toml`, then `cargo check` so `Cargo.lock` follows.
2. Rename the `## Unreleased` heading in `CHANGELOG.md` to `## X.Y.Z — DATE`
   and add a two- or three-sentence lede.
3. Add a matching `<release>` block at the top of
   `dist/com.smallswope.Calix.metainfo.xml`, and repoint the `<screenshot>` URLs
   at the new tag.
4. Bump `pkgver` in `packaging/aur/PKGBUILD`. If `Cargo.lock` changed,
   regenerate `flatpak/cargo-sources.json` (see Flathub below).
5. Run all four CI gates plus `scripts/check-package.sh`.
6. Commit, tag `vX.Y.Z`, push the tag. `.github/workflows/release.yml` builds
   the archive and publishes the GitHub release.

The screenshot URLs in the metainfo point at the tag, so they 404 between the
commit and the tag push. That is expected; verify them after pushing.

## 2. AUR

`packaging/aur/PKGBUILD` ships with `sha256sums=('SKIP')` and **must not be
published that way**. After the tag is pushed:

```sh
curl -sL https://github.com/ianswope/calix/archive/refs/tags/vX.Y.Z.tar.gz \
  | sha256sum
```

Put that hash in `sha256sums`, then `makepkg --printsrcinfo > .SRCINFO` and
push to the AUR remote. Verify with a clean `makepkg -si` in a container before
publishing — the PKGBUILD builds from source and has never been run on a
machine without the project's own toolchain already present.

## 3. Flathub

`flatpak/com.smallswope.Calix.json` builds the checkout it sits in. Flatpak
builders have no network, so every crate in `Cargo.lock` is vendored in
`flatpak/cargo-sources.json`. `scripts/check-flatpak-sources.py` fails when
the two disagree, and `scripts/check-package.sh` runs that check.

Regenerate the vendored list whenever `Cargo.lock` changes.
`flatpak-cargo-generator` has to be on `PATH`:

```sh
scripts/generate-flatpak-sources.sh
```

"Start Calix when you sign in" uses the Background portal's `RequestBackground`
when `/.flatpak-info` is present. The portal writes the login entry on the
host, and the switch follows the autostart bit in the portal's answer. Outside
a sandbox, Calix still writes `$XDG_CONFIG_HOME/autostart/com.smallswope.Calix.desktop`.

### App ID

The app ID is `com.smallswope.Calix`. Flathub requires the ID's domain to be
one the developer controls, and https://smallswope.com/calix is the app's
page there. Flathub's verification token goes in
`https://smallswope.com/.well-known/org.flathub.VerifiedApps.txt`, one token
per line. Flathub will not rename an app soon after accepting it, so the ID
must not change again.

The ID was `com.ianswope.Calix` through 0.11.0. Two things keep that name on
purpose: the keyring label saved sign-ins are stored under, so they keep
working, and `LEGACY_FILE_NAME` in `src/autostart.rs`, which moves an old
login entry to the new name on first launch. The install and uninstall
scripts also remove desktop, icon and metainfo files left under the old ID.

### Sandbox permissions

Besides the display, GPU and IPC basics:

- `--share=network`: sync, and the loopback redirect Google sign-in returns to.
- `--talk-name=org.freedesktop.secrets`: the `keyring` crate talks to the
  Secret Service directly to store tokens and app passwords.
- `--filesystem=xdg-config/omarchy:ro` and `~/.local/state/omarchy:ro`: the
  active Omarchy theme's `colors.toml`, read and watched for theme switches.
- `--filesystem=xdg-config/alacritty:ro`: the terminal font Calix matches.

Inside a sandbox `XDG_CONFIG_HOME` and `XDG_STATE_HOME` point into
`~/.var/app/com.smallswope.Calix`, so those two lookups go through
`xdg::host_config_home()` and `xdg::host_state_home()`, which read
`HOST_XDG_*` instead. Notifications and opening the browser go through
portals and need no permission.

### Submission

A Flathub submission replaces the `dir` source with the release commit. Use
the `cargo-sources.json` from that same revision:

```json
{
  "type": "git",
  "url": "https://github.com/ianswope/calix.git",
  "commit": "<output of git rev-parse vX.Y.Z^{commit}>"
}
```

The manifest targets `org.gnome.Platform` 50; GNOME 48 reached end of life on
2026-03-24, so it cannot be used. Its Rust SDK extension is
`org.freedesktop.Sdk.Extension.rust-stable//25.08`: the SDK extension point is
version 25.08, and branch 50 is not published. Leave `sdk-extensions` as the
bare id, and install the 25.08 branch before a local build. Check the runtime
is still current at submission time.

## 4. Homebrew

`Formula/calix.rb` installs the tagged release. `brew install --HEAD` still
builds master. After the tag is pushed, set `url` to
`https://github.com/ianswope/calix/archive/refs/tags/vX.Y.Z.tar.gz` and
`sha256` to the same digest as the AUR source archive. Calix needs a GTK4
session, and Homebrew's Linux users mostly do not have one.
