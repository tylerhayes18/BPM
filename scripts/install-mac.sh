#!/bin/zsh
# One-shot installer for SpotiSnatch on Apple Silicon / Intel Macs.
# Downloads the latest prebuilt build from GitHub and puts the app on your Desktop.
# No Rust, no Xcode, nothing else to install.
#
#   curl -fsSL https://raw.githubusercontent.com/tylerhayes18/SpotiSnatch/main/scripts/install-mac.sh | zsh
#
# Or pass a release tag:  ... | zsh -s v1.0.0
set -euo pipefail

REPO="tylerhayes18/SpotiSnatch"
TAG="${1:-latest}"
BIN="$HOME/.local/bin/spotisnatch"
APP="$HOME/Desktop/SpotiSnatch.app"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

echo "→ Finding the latest SpotiSnatch build…"
if [[ "$TAG" == "latest" ]]; then
  REL_URL="https://api.github.com/repos/$REPO/releases/latest"
else
  REL_URL="https://api.github.com/repos/$REPO/releases/tags/$TAG"
fi
ASSETS=$(curl -fsSL "$REL_URL" | python3 -c '
import json,sys
d=json.load(sys.stdin)
for a in d.get("assets",[]):
    print(a["name"], a["browser_download_url"])
')
MAC_BIN=$(printf '%s\n' "$ASSETS" | awk '$1=="spotisnatch-macos-universal"{print $2}' | head -1)
MAC_BIN_X86=$(printf '%s\n' "$ASSETS" | awk '$1=="spotisnatch-macos-x86_64"{print $2}' | head -1)
MAC_BIN_ARM=$(printf '%s\n' "$ASSETS" | awk '$1=="spotisnatch-macos-aarch64"{print $2}' | head -1)
APP_TAR=$(printf '%s\n' "$ASSETS" | awk '$1=="SpotiSnatch.app.tar.gz"{print $2}' | head -1)

ARCH="$(uname -m)"
URL="$MAC_BIN"
if [[ -z "$URL" ]]; then
  if [[ "$ARCH" == "arm64" ]]; then URL="$MAC_BIN_ARM"; else URL="$MAC_BIN_X86"; fi
fi
if [[ -z "$URL" ]]; then
  echo "✗ No macOS build found in the release. Open the GitHub release page and download the binary manually."
  exit 1
fi

echo "→ Downloading spotisnatch for $ARCH…"
curl -fsSL "$URL" -o "$TMP/spotisnatch"
mkdir -p "$HOME/.local/bin"
# -a: include our own ancestors — when the app updates itself this script runs
# under the server it is replacing, and macOS pkill otherwise skips ancestors.
pkill -a -f "spotisnatch serve" 2>/dev/null || true
mv -f "$TMP/spotisnatch" "$BIN"
chmod +x "$BIN"
# Gatekeeper: a downloaded, unsigned binary is quarantined; clear it so it runs.
xattr -dr com.apple.quarantine "$BIN" 2>/dev/null || true
echo "✓ binary -> $BIN"

if [[ -d /Applications/SpotiSnatch.app ]]; then
  # Came from the Mac installer. That launcher runs whatever server is in
  # ~/.local/bin, so it is already up to date; don't add a second copy.
  APP=/Applications/SpotiSnatch.app
elif [[ -n "$APP_TAR" ]]; then
  echo "→ Installing SpotiSnatch.app on your Desktop…"
  curl -fsSL "$APP_TAR" -o "$TMP/app.tar.gz"
  mkdir -p "$HOME/Desktop"
  rm -rf "$APP"
  tar -xzf "$TMP/app.tar.gz" -C "$HOME/Desktop"
  xattr -dr com.apple.quarantine "$APP" 2>/dev/null || true
  echo "✓ $APP"
else
  # Build the tiny launcher locally if the release didn't ship one.
  if command -v swiftc >/dev/null 2>&1; then
    echo "→ Building the desktop launcher…"
    cat > "$TMP/launcher.swift" <<'SWIFT'
import AppKit
import Foundation
let home = FileManager.default.homeDirectoryForCurrentUser.path
let bin = "\(home)/.local/bin/spotisnatch"
let port = 7891
let base = URL(string: "http://127.0.0.1:\(port)")!
func up() -> Bool { let sem = DispatchSemaphore(value: 0); var ok=false
  var r = URLRequest(url: base.appendingPathComponent("api/status")); r.timeoutInterval=1.5
  URLSession.shared.dataTask(with: r){_,resp,_ in if let h=resp as? HTTPURLResponse {ok = h.statusCode==200}; sem.signal()}.resume()
  _ = sem.wait(timeout: .now()+2); return ok }
func ensure() { if up() {return}
  let p = Process(); p.executableURL=URL(fileURLWithPath: bin); p.arguments=["serve","--no-open"]
  try? p.run(); for _ in 0..<40 { if up() {return}; Thread.sleep(forTimeInterval:0.25) } }
class D: NSObject, NSApplicationDelegate {
  func applicationDidFinishLaunching(_ n: Notification) {
    ensure(); NSWorkspace.shared.open(base)
    DispatchQueue.main.asyncAfter(deadline: .now()+0.6) { NSApp.terminate(nil) }
  }
  func application(_ a: NSApplication, open urls: [URL]) {
    ensure(); for u in urls {
      let link = u.absoluteString.replacingOccurrences(of: "spotisnatch://", with: "")
      var r = URLRequest(url: base.appendingPathComponent("api/download")); r.httpMethod="POST"
      r.setValue("application/json", forHTTPHeaderField:"Content-Type")
      r.httpBody = try? JSONSerialization.data(withJSONObject:["url":link])
      let sem=DispatchSemaphore(value:0); URLSession.shared.dataTask(with:r){_,_,_ in sem.signal()}.resume(); _=sem.wait(timeout:.now()+3) }
    NSWorkspace.shared.open(base)
    DispatchQueue.main.asyncAfter(deadline: .now()+0.6) { NSApp.terminate(nil) }
  }
}
let app = NSApplication.shared; app.setActivationPolicy(.prohibited); let d = D(); app.delegate = d; app.run()
SWIFT
    swiftc -O -o "$TMP/SpotiSnatchApp" "$TMP/launcher.swift" 2>/dev/null || true
    if [[ -x "$TMP/SpotiSnatchApp" ]]; then
      rm -rf "$APP"; mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
      cp "$TMP/SpotiSnatchApp" "$APP/Contents/MacOS/SpotiSnatchApp"
      cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleName</key><string>SpotiSnatch</string>
<key>CFBundleDisplayName</key><string>SpotiSnatch</string>
<key>CFBundleIdentifier</key><string>com.spotisnatch.app</string>
<key>CFBundleVersion</key><string>1.1.3</string>
<key>CFBundleShortVersionString</key><string>1.1.3</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleExecutable</key><string>SpotiSnatchApp</string>
<key>LSMinimumSystemVersion</key><string>13.0</string>
<key>LSUIElement</key><true/>
<key>CFBundleURLTypes</key><array><dict>
<key>CFBundleURLSchemes</key><array><string>spotisnatch</string></array>
</dict></array>
</dict></plist>
PLIST
      codesign --force --deep --sign - "$APP" >/dev/null 2>&1 || true
      echo "✓ $APP"
    fi
  fi
fi

# Apple Music support: installs the small Python bridge the first time, if a
# Python interpreter is already on the machine. Otherwise the app does it on
# first use of the Apple Music tab.
if command -v uv >/dev/null 2>&1 || command -v python3 >/dev/null 2>&1; then
  echo "→ Preparing Apple Music support (one-time, about 70 MB)…"
  "$BIN" setup-apple 2>&1 | tail -1 || true
fi

echo
echo "Done. Opening SpotiSnatch — sign in with your Spotify account when the browser asks."
open "$APP" 2>/dev/null || open "http://127.0.0.1:7891/" 2>/dev/null || true
