#!/bin/zsh
# Install / refresh spotisnatch for the current user:
#   - build the release binary -> ~/.local/bin/spotisnatch
#   - build the native desktop app  -> ~/Desktop/SpotiSnatch.app (launcher + spotisnatch:// handler)
#   - optional background agent:     ./install.sh --agent  (LaunchAgent, not enabled by default)
set -euo pipefail

SRC_DIR="${0:A:h}"
BIN="$HOME/.local/bin/spotisnatch"
APP="$HOME/Desktop/SpotiSnatch.app"

echo "Building release binary…"
(cd "$SRC_DIR" && PATH="$HOME/.cargo/bin:$PATH" cargo build --release)

mkdir -p "$HOME/.local/bin"
# -a: include our own ancestors (macOS pkill otherwise skips them).
pkill -a -f "spotisnatch serve" 2>/dev/null || true
cp -f "$SRC_DIR/target/release/spotisnatch" "$BIN"
chmod +x "$BIN"
echo "✓ binary -> $BIN"

# --- desktop app ------------------------------------------------------------
# Build the launcher (universal: Apple Silicon + Intel) if it isn't there.
if [[ ! -x "$SRC_DIR/app/SpotiSnatchApp-universal" ]]; then
  (cd "$SRC_DIR/app" && swiftc -O -o SpotiSnatchApp SpotiSnatchApp.swift \
    && (swiftc -O -target x86_64-apple-macos13.0 -o SpotiSnatchApp-x86_64 SpotiSnatchApp.swift 2>/dev/null \
        && lipo -create SpotiSnatchApp SpotiSnatchApp-x86_64 -output SpotiSnatchApp-universal \
        || cp SpotiSnatchApp SpotiSnatchApp-universal))
fi
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp -f "$SRC_DIR/app/SpotiSnatchApp-universal" "$APP/Contents/MacOS/SpotiSnatchApp"
cp -f "$SRC_DIR/icon/SpotiSnatch.icns" "$APP/Contents/Resources/SpotiSnatch.icns"
cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>SpotiSnatch</string>
  <key>CFBundleDisplayName</key><string>SpotiSnatch</string>
  <key>CFBundleIdentifier</key><string>com.spotisnatch.app</string>
  <key>CFBundleVersion</key><string>1.1.3</string>
  <key>CFBundleShortVersionString</key><string>1.1.3</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleExecutable</key><string>SpotiSnatchApp</string>
  <key>CFBundleIconFile</key><string>SpotiSnatch</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSUIElement</key><true/>
  <key>NSHighResolutionCapable</key><true/>
  <key>CFBundleURLTypes</key>
  <array><dict>
    <key>CFBundleURLName</key><string>SpotiSnatch link</string>
    <key>CFBundleURLSchemes</key><array><string>spotisnatch</string></array>
  </dict></array>
</dict>
</plist>
PLIST
codesign --force --deep --sign - "$APP" >/dev/null 2>&1 || true
/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "$APP" >/dev/null 2>&1 || true
echo "✓ desktop app -> $APP"

if [[ "${1:-}" == "--agent" ]]; then
  AGENT="$HOME/Library/LaunchAgents/com.spotisnatch.agent.plist"
  mkdir -p "$HOME/Library/LaunchAgents"
  cat > "$AGENT" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>com.spotisnatch.agent</string>
  <key>ProgramArguments</key><array><string>$BIN</string><string>serve</string><string>--no-open</string></array>
  <key>RunAtLoad</key><true/>
  <key>StandardOutPath</key><string>$HOME/Library/Logs/spotisnatch.log</string>
  <key>StandardErrorPath</key><string>$HOME/Library/Logs/spotisnatch.err.log</string>
</dict></plist>
PLIST
  echo "✓ LaunchAgent written: $AGENT"
fi

if [[ "${1:-}" != "--no-apple" ]]; then
  echo
  echo "Preparing Apple Music support (one-time, ~70 MB)…"
  "$BIN" setup-apple || echo "  (Apple Music setup will retry when the app first uses that tab)"
fi

echo
echo "Done. Open ~/Desktop/SpotiSnatch.app (or type 'spotisnatch' in Terminal)."
