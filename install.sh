#!/bin/zsh
# Install / refresh bpm for the current user:
#   - build the release binary -> ~/.local/bin/bpm
#   - build the desktop app     -> ~/Desktop/BPM.app (launcher + bpm:// handler)
#   - optional background agent:  ./install.sh --agent  (LaunchAgent, not enabled by default)
set -euo pipefail

SRC_DIR="${0:A:h}"
BIN="$HOME/.local/bin/bpm"
APP="$HOME/Desktop/BPM.app"

echo "Building release binary…"
(cd "$SRC_DIR" && PATH="$HOME/.cargo/bin:$PATH" cargo build --release)

mkdir -p "$HOME/.local/bin"
# -a: include our own ancestors (macOS pkill otherwise skips them).
# Stop whichever server holds the loopback port, whatever its binary is called.
lsof -tiTCP:7891 -sTCP:LISTEN 2>/dev/null | xargs kill 2>/dev/null || true
pkill -a -f "bpm serve" 2>/dev/null || true
cp -f "$SRC_DIR/target/release/bpm" "$BIN"
chmod +x "$BIN"
echo "✓ binary -> $BIN"

# --- desktop app ------------------------------------------------------------
# Build the launcher (universal: Apple Silicon + Intel) if it isn't there.
if [[ ! -x "$SRC_DIR/app/BPMApp-universal" ]]; then
  (cd "$SRC_DIR/app" && swiftc -O -o BPMApp BPMApp.swift \
    && (swiftc -O -target x86_64-apple-macos13.0 -o BPMApp-x86_64 BPMApp.swift 2>/dev/null \
        && lipo -create BPMApp BPMApp-x86_64 -output BPMApp-universal \
        || cp BPMApp BPMApp-universal))
fi
rm -rf "$APP"
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
cp -f "$SRC_DIR/app/BPMApp-universal" "$APP/Contents/MacOS/BPMApp"
cp -f "$SRC_DIR/icon/BPM.icns" "$APP/Contents/Resources/BPM.icns"
cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>BPM</string>
  <key>CFBundleDisplayName</key><string>BPM</string>
  <key>CFBundleIdentifier</key><string>com.bpm.app</string>
  <key>CFBundleVersion</key><string>1.2.0</string>
  <key>CFBundleShortVersionString</key><string>1.2.0</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleExecutable</key><string>BPMApp</string>
  <key>CFBundleIconFile</key><string>BPM</string>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
  <key>LSUIElement</key><true/>
  <key>NSHighResolutionCapable</key><true/>
  <key>CFBundleURLTypes</key>
  <array><dict>
    <key>CFBundleURLName</key><string>BPM link</string>
    <key>CFBundleURLSchemes</key><array><string>bpm</string></array>
  </dict></array>
</dict>
</plist>
PLIST
codesign --force --deep --sign - "$APP" >/dev/null 2>&1 || true
/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f "$APP" >/dev/null 2>&1 || true
echo "✓ desktop app -> $APP"

if [[ "${1:-}" == "--agent" ]]; then
  AGENT="$HOME/Library/LaunchAgents/com.bpm.agent.plist"
  mkdir -p "$HOME/Library/LaunchAgents"
  cat > "$AGENT" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>com.bpm.agent</string>
  <key>ProgramArguments</key><array><string>$BIN</string><string>serve</string><string>--no-open</string></array>
  <key>RunAtLoad</key><true/>
  <key>StandardOutPath</key><string>$HOME/Library/Logs/bpm.log</string>
  <key>StandardErrorPath</key><string>$HOME/Library/Logs/bpm.err.log</string>
</dict></plist>
PLIST
  echo "✓ LaunchAgent written: $AGENT"
fi

if [[ "${1:-}" != "--no-runtime" ]]; then
  echo
  echo "Preparing the auxiliary Python runtime (one-time, ~70 MB)…"
  "$BIN" setup-source || echo "  (runtime provisioning will retry on first use)"
fi

echo
echo "Done. Open ~/Desktop/BPM.app (or type 'bpm' in Terminal)."
