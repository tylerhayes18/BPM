#!/bin/zsh
# Build everything a release needs, for the version in Cargo.toml:
#   spotisnatch-macos-universal  the server, used by install-mac.sh and self-update
#   SpotiSnatch.app.tar.gz       the launcher alone, used by install-mac.sh
#   SpotiSnatch.pkg              the Mac installer, used by the download page
#
#   scripts/release.sh                    build into target/dist
#   scripts/release.sh --publish NOTES.md build, then tag and publish on GitHub
set -euo pipefail
cd "${0:A:h}/.."
export PATH="$HOME/.cargo/bin:$PATH"
V=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
D=target/dist/$V
A=$D/SpotiSnatch.app
rm -rf "$D"; mkdir -p "$A/Contents/MacOS" "$A/Contents/Resources" "$D/obj"

cargo build --release --target aarch64-apple-darwin --target x86_64-apple-darwin
lipo -create target/{aarch64,x86_64}-apple-darwin/release/spotisnatch -output "$D/spotisnatch-macos-universal"
for a in arm64 x86_64; do
  swiftc -O -target $a-apple-macos13.0 -o "$D/obj/$a" app/SpotiSnatchApp.swift
done
lipo -create "$D/obj/arm64" "$D/obj/x86_64" -output "$A/Contents/MacOS/SpotiSnatchApp"
cp icon/SpotiSnatch.icns "$A/Contents/Resources/"
# install.sh holds the one copy of the app's Info.plist.
sed -n '/^<?xml/,/^<\/plist>/p;/^<\/plist>/q' install.sh > "$A/Contents/Info.plist"
for k in CFBundleVersion CFBundleShortVersionString; do
  plutil -replace $k -string "$V" "$A/Contents/Info.plist"
done

codesign --force --sign - "$A"
tar -czf "$D/SpotiSnatch.app.tar.gz" -C "$D" SpotiSnatch.app
mkdir "$A/Contents/Helpers"
cp "$D/spotisnatch-macos-universal" "$A/Contents/Helpers/spotisnatch"
codesign --force --deep --sign - "$A"
codesign --verify --deep --strict "$A"
mkdir "$D/root"; ditto "$A" "$D/root/SpotiSnatch.app"
# Not relocatable: otherwise macOS "upgrades" any older copy it finds elsewhere
# (such as the Desktop) and nothing appears in Applications.
pkgbuild --analyze --root "$D/root" "$D/obj/parts.plist" >/dev/null
plutil -replace 0.BundleIsRelocatable -bool NO "$D/obj/parts.plist"
pkgbuild --root "$D/root" --component-plist "$D/obj/parts.plist" --identifier com.spotisnatch.app \
  --version "$V" --install-location /Applications --scripts installer/scripts "$D/obj/component.pkg" >/dev/null
productbuild --distribution installer/distribution.xml --resources installer/resources \
  --package-path "$D/obj" "$D/SpotiSnatch.pkg" >/dev/null
[[ "$("$D/spotisnatch-macos-universal" version)" == "spotisnatch $V" ]]
echo "✓ built $V in $D"

if [[ "${1:-}" == "--publish" ]]; then
  [[ -f "${2:-}" ]] || { echo "Give a release notes file."; exit 1; }
  [[ -z "$(git status --porcelain)" ]] || { echo "Commit your changes first."; exit 1; }
  git push origin main
  git tag "v$V"; git push origin "v$V"
  gh release create "v$V" "$D"/{spotisnatch-macos-universal,SpotiSnatch.app.tar.gz,SpotiSnatch.pkg} \
    --verify-tag --title "SpotiSnatch v$V" --notes-file "$2"
fi
