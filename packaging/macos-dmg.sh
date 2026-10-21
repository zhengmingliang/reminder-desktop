#!/usr/bin/env bash
# 打出 .dmg 安装盘,里面是一个 .app 和指向「应用程序」的快捷方式。
# 用法:./packaging/macos-dmg.sh [版本号,可带 v 前缀]
# 不传版本号时取 app/Cargo.toml 里的 version。文件在 dist/。只能在 macOS 上跑。
set -euo pipefail

root=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
cd "$root"

if [[ "$(uname -s)" != "Darwin" ]]; then
    echo "这个脚本只能在 macOS 上跑" >&2
    exit 1
fi

version="${1:-}"
if [[ -z "$version" ]]; then
    version=$(awk -F '"' '/^version = / { print $2; exit }' app/Cargo.toml)
fi
version="${version#v}"
if [[ -z "$version" ]]; then
    echo "读不到版本号" >&2
    exit 1
fi

case "$(uname -m)" in
    x86_64) arch=x86_64 ;;
    arm64 | aarch64) arch=aarch64 ;;
    *)
        echo "不支持的架构:$(uname -m)" >&2
        exit 1
        ;;
esac

app_name="桌面提醒"
name="reminder-desktop-${version}-macos-${arch}"
image="$root/dist/${name}.dmg"
checksum="$image.sha256"

echo "构建 reminder-desktop $version"
cargo build --release -p reminder-desktop

built="target/release/reminder-desktop"
if [[ ! -f "$built" ]]; then
    echo "没有找到 $built" >&2
    exit 1
fi

echo "运行 --check"
"$built" --check

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
bundle="$stage/dmg/${app_name}.app"
mkdir -p "$bundle/Contents/MacOS" "$bundle/Contents/Resources"

cp "$built" "$bundle/Contents/MacOS/reminder-desktop"
chmod +x "$bundle/Contents/MacOS/reminder-desktop"

# .icns 由 icon-128.png 缩放生成。想更清晰就把 app/assets/icon-128.png 换成 1024x1024 的图。
iconset="$stage/icon.iconset"
mkdir -p "$iconset"
for size in 16 32 64 128 256 512; do
    sips -z "$size" "$size" app/assets/icon-128.png \
        --out "$iconset/icon_${size}x${size}.png" >/dev/null
done
cp "$iconset/icon_256x256.png" "$iconset/icon_128x128@2x.png"
sips -z 1024 1024 app/assets/icon-128.png \
    --out "$iconset/icon_512x512@2x.png" >/dev/null
iconutil -c icns "$iconset" -o "$bundle/Contents/Resources/icon.icns"

cat >"$bundle/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>${app_name}</string>
    <key>CFBundleDisplayName</key>
    <string>${app_name}</string>
    <key>CFBundleIdentifier</key>
    <string>com.reminder-desktop.app</string>
    <key>CFBundleExecutable</key>
    <string>reminder-desktop</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleIconFile</key>
    <string>icon</string>
    <key>CFBundleVersion</key>
    <string>${version}</string>
    <key>CFBundleShortVersionString</key>
    <string>${version}</string>
    <key>LSMinimumSystemVersion</key>
    <string>11.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
</dict>
</plist>
EOF

# arm64 的 mach-o 自带链接器给的 ad-hoc 签名;拷进 .app 后再补一次,保证校验一致。
codesign --force --sign - "$bundle" 2>/dev/null || true

ln -s /Applications "$stage/dmg/Applications"

mkdir -p "$root/dist"
rm -f "$image" "$checksum"
hdiutil create -volname "$app_name" -srcfolder "$stage/dmg" \
    -ov -format UDZO "$image"

shasum -a 256 "$image" | awk -v f="$(basename "$image")" '{ print $1 "  " f }' >"$checksum"
cat "$checksum"

# 用仓库内的相对路径,上传动作才认得。
if [[ -n "${GITHUB_OUTPUT:-}" ]]; then
    {
        echo "archive=dist/${name}.dmg"
        echo "sha=dist/${name}.dmg.sha256"
        echo "label=$name"
    } >>"$GITHUB_OUTPUT"
fi

echo "已打包:$image"
