#!/bin/zsh
# Build release artifacts for the version in Cargo.toml:
#   bpm-macos-universal          standalone binary (install-mac.sh, self-update)
#   BPM.app.tar.gz               launcher bundle archive
#   BPM.pkg                      macOS installer package (download page)
#
#   scripts/release.sh                    build into target/dist
#   scripts/release.sh --publish NOTES.md build, then tag and publish on GitHub
set -euo pipefail
cd "${0:A:h}/.."
export PATH="$HOME/.cargo/bin:$PATH"
V=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
D=target/dist/$V
A=$D/BPM.app
rm -rf "$D"; mkdir -p "$A/Contents/MacOS" "$A/Contents/Resources" "$D/obj"

cargo build --release --target aarch64-apple-darwin --target x86_64-apple-darwin
lipo -create target/{aarch64,x86_64}-apple-darwin/release/bpm -output "$D/bpm-macos-universal"
for a in arm64 x86_64; do
  swiftc -O -target $a-apple-macos13.0 -o "$D/obj/$a" app/BPMApp.swift
done
lipo -create "$D/obj/arm64" "$D/obj/x86_64" -output "$A/Contents/MacOS/BPMApp"
cp icon/BPM.icns "$A/Contents/Resources/"
# install.sh holds the one copy of the app's Info.plist.
sed -n '/^<?xml/,/^<\/plist>/p;/^<\/plist>/q' install.sh > "$A/Contents/Info.plist"
for k in CFBundleVersion CFBundleShortVersionString; do
  plutil -replace $k -string "$V" "$A/Contents/Info.plist"
done

codesign --force --sign - "$A"
tar -czf "$D/BPM.app.tar.gz" -C "$D" BPM.app
mkdir "$A/Contents/Helpers"
cp "$D/bpm-macos-universal" "$A/Contents/Helpers/bpm"
codesign --force --deep --sign - "$A"
codesign --verify --deep --strict "$A"
mkdir "$D/root"; ditto "$A" "$D/root/BPM.app"
# Not relocatable: otherwise macOS "upgrades" any older copy it finds elsewhere
# (such as the Desktop) and nothing appears in Applications.
pkgbuild --analyze --root "$D/root" "$D/obj/parts.plist" >/dev/null
plutil -replace 0.BundleIsRelocatable -bool NO "$D/obj/parts.plist"
pkgbuild --root "$D/root" --component-plist "$D/obj/parts.plist" --identifier com.bpm.app \
  --version "$V" --install-location /Applications --scripts installer/scripts "$D/obj/component.pkg" >/dev/null
productbuild --distribution installer/distribution.xml --resources installer/resources \
  --package-path "$D/obj" "$D/BPM.pkg" >/dev/null
[[ "$("$D/bpm-macos-universal" version)" == "bpm $V" ]]
echo "✓ built $V in $D"

if [[ "${1:-}" == "--publish" ]]; then
  [[ -f "${2:-}" ]] || { echo "Give a release notes file."; exit 1; }
  [[ -z "$(git status --porcelain)" ]] || { echo "Commit your changes first."; exit 1; }
  git push origin main
  git tag "v$V"; git push origin "v$V"
  gh release create "v$V" "$D"/{bpm-macos-universal,BPM.app.tar.gz,BPM.pkg} \
    --verify-tag --title "BPM v$V" --notes-file "$2"
fi
