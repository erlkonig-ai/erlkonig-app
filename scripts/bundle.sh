#!/bin/sh
# One app executable. Client-scoped stdio uses a forwarding-only mode of it.
# Usage: scripts/bundle.sh [--release-dir DIR | --reuse-app APP] [--out DIR] [--sign IDENTITY] [--kit-tool EXE] [--icon-renderer EXE] [--source-inventory JSON --source-inventory-sha256 SHA256]
set -eu
repo=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
release=${CARGO_TARGET_DIR:-$repo/target}/release
executable=
out=$repo/dist.noindex
identity=${ERLKONIG_SIGN_IDENTITY:--}
reuse=
kit_tool=
icon_renderer=
source_inventory=
source_inventory_sha256=
while [ $# -gt 0 ]; do
    case $1 in
        --release-dir) release=$2; shift 2 ;;
        --reuse-app) reuse=$2; shift 2 ;;
        --out) out=$2; shift 2 ;;
        --sign) identity=$2; shift 2 ;;
        --kit-tool) kit_tool=$2; shift 2 ;;
        --icon-renderer) icon_renderer=$2; shift 2 ;;
        --source-inventory) source_inventory=$2; shift 2 ;;
        --source-inventory-sha256) source_inventory_sha256=$2; shift 2 ;;
        -h|--help) sed -n '2,3p' "$0"; exit 0 ;;
        *) echo "bundle: unknown argument: $1" >&2; exit 1 ;;
    esac
done
[ "$(uname -s)" = Darwin ] || { echo 'bundle: macOS is required' >&2; exit 1; }
if [ -n "$source_inventory$source_inventory_sha256" ] && [ "$identity" != - ]; then
    echo 'bundle: inventory provenance is for ad-hoc development staging only' >&2
    exit 1
fi
if [ -n "$reuse" ]; then
    codesign --verify --deep --strict "$reuse"
    [ -f "$reuse/Contents/Resources/provenance.txt" ] || { echo 'bundle: reused app needs binary provenance' >&2; exit 1; }
    reuse=$(CDPATH= cd -- "$reuse" && pwd -P)
    executable=$reuse/Contents/MacOS/erlkonig
fi
if [ -n "$kit_tool" ]; then
    [ -x "$kit_tool" ] || { echo "bundle: missing kit tool $kit_tool" >&2; exit 1; }
    kit_tool=$(CDPATH= cd -- "$(dirname -- "$kit_tool")" && pwd -P)/$(basename -- "$kit_tool")
    if [ -n "$reuse" ]; then
        case "$kit_tool" in "$reuse/"*) echo 'bundle: --kit-tool must be outside --reuse-app' >&2; exit 1 ;; esac
    fi
fi
# Cargo builds erlkonig-mac; the bundle's CFBundleExecutable is erlkonig.
executable=${executable:-$release/erlkonig-mac}
[ -x "$executable" ] || { echo "bundle: missing executable $executable" >&2; exit 1; }
[ -f "$repo/notices/manifest.json" ] && [ -f "$repo/notices/README.txt" ] || { echo "bundle: missing prepared notices" >&2; exit 1; }
# Verify before creating staging, rendering icons or signing. Explicit retained
# inventories are development provenance; Git mode requires each exact repo root.
set -- "$repo" --output "$out"
[ -z "$reuse" ] || set -- "$@" --packaging-only
if [ -n "$source_inventory$source_inventory_sha256" ]; then
    set -- "$@" --source-inventory "$source_inventory" --source-inventory-sha256 "$source_inventory_sha256"
fi
source_provenance=$(python3 -I "$repo/scripts/bundle-provenance.py" "$@")
mkdir -p "$out"
out=$(CDPATH= cd -- "$out" && pwd -P)
app=$out/Erlkonig.app
tmp=$out/.Erlkonig.app.tmp-$$
tmp_unsigned=$out/.rust-kits-unsigned.tmp-$$
trap 'rm -rf "$tmp" "$tmp_unsigned"' EXIT
mkdir -p "$tmp/Contents/MacOS" "$tmp/Contents/Resources"
cp "$repo/macos/Info.plist" "$tmp/Contents/Info.plist"
printf 'APPL????' >"$tmp/Contents/PkgInfo"
cp "$executable" "$tmp/Contents/MacOS/erlkonig"
chmod 755 "$tmp/Contents/MacOS/erlkonig"
cp -R "$repo/plugin" "$tmp/Contents/Resources/plugin"
cp -R "$repo/notices" "$tmp/Contents/Resources/notices"
# Rust guest dependency kits: built and signed inside-out (dylibs signed and
# hashed into kit.json strictly before provenance.txt and outer app signing).
# A reused app never executes its own binary; pass --kit-tool to re-sign/verify
# reused kits under a new identity.
rust_kit_receipt=
rust_kit_verifier=
if [ -n "$reuse" ]; then
    if [ -d "$reuse/Contents/Resources/rust-kits" ]; then
        if [ -n "$kit_tool" ]; then
            rust_kit_verifier=$kit_tool
            if [ "$identity" = - ]; then
                rust_kit_receipt=$("$kit_tool" rust-kit sign --from "$reuse/Contents/Resources/rust-kits" \
                    --out-dir "$tmp/Contents/Resources/rust-kits" --identity "$identity" --timestamp=none)
            else
                rust_kit_receipt=$("$kit_tool" rust-kit sign --from "$reuse/Contents/Resources/rust-kits" \
                    --out-dir "$tmp/Contents/Resources/rust-kits" --identity "$identity" --options-runtime --timestamp)
            fi
        elif [ "$identity" = - ]; then
            cp -R "$reuse/Contents/Resources/rust-kits" "$tmp/Contents/Resources/rust-kits"
            rust_kit_receipt=$(python3 -I - "$tmp/Contents/Resources/rust-kits" <<'PYKIT'
import json, pathlib, sys
root = pathlib.Path(sys.argv[1])
kits = []
for sub in sorted(root.iterdir()):
    if sub.is_dir() and not sub.is_symlink():
        m = json.loads((sub / "kit.json").read_text())
        kits.append({"name": m["name"], "source_digest": m["source_digest"], "digest": m["digest"], "file_count": len(m["files"])})
print(json.dumps({"kits": kits}))
PYKIT
)
        else
            echo 'bundle: --reuse-app with rust-kits and non-ad-hoc --sign requires --kit-tool' >&2
            exit 1
        fi
    fi
else
    stage_tool=${kit_tool:-$executable}
    rust_kit_verifier=$stage_tool
    "$stage_tool" rust-kit stage --guests-dir "$repo/guests" \
        --out-dir "$tmp_unsigned" --target-dir "$out/rust-kit-target.noindex" >/dev/null
    if [ "$identity" = - ]; then
        rust_kit_receipt=$("$stage_tool" rust-kit sign --from "$tmp_unsigned" \
            --out-dir "$tmp/Contents/Resources/rust-kits" --identity "$identity" --timestamp=none)
    else
        rust_kit_receipt=$("$stage_tool" rust-kit sign --from "$tmp_unsigned" \
            --out-dir "$tmp/Contents/Resources/rust-kits" --identity "$identity" --options-runtime --timestamp)
    fi
    rm -rf "$tmp_unsigned"
fi
if [ -n "$icon_renderer" ]; then
    "$repo/scripts/make-app-icon.sh" "$out/icon.noindex" "$icon_renderer"
else
    "$repo/scripts/make-app-icon.sh" "$out/icon.noindex"
fi
cp "$out/icon.noindex/Erlkonig.icns" "$tmp/Contents/Resources/Erlkonig.icns"
if [ -n "$reuse" ]; then
    binary_provenance=$reuse/Contents/Resources/provenance.txt
    if [ -f "$reuse/Contents/Resources/binary-provenance.txt" ]; then
        binary_provenance=$reuse/Contents/Resources/binary-provenance.txt
    fi
    cp "$binary_provenance" "$tmp/Contents/Resources/binary-provenance.txt"
fi
{
    printf 'built %s\n' "$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    printf '%s\n' "$source_provenance"
    if [ -n "$reuse" ]; then
        printf 'app-source-role packaging-only\n'
        printf 'packaging-only-reused-executable true\n'
        printf 'binary-build-provenance binary-provenance.txt\n'
        printf 'binary-provenance-sha256 %s\n' "$(shasum -a 256 "$tmp/Contents/Resources/binary-provenance.txt" | cut -d' ' -f1)"
    else
        printf 'composition Faculty catalog with workspace-scoped ERP and Revolver importer\n'
    fi
    printf 'cargo-lock-sha256 %s\n' "$(shasum -a 256 "$repo/Cargo.lock" | cut -d' ' -f1)"
    if [ -n "${rust_kit_receipt:-}" ]; then
        printf '%s\n' "$rust_kit_receipt" | python3 -I -c 'import json,sys; doc=json.load(sys.stdin); kits=doc["kits"] if "kits" in doc else [doc]
for r in kits:
    print("rust-kit %s source-digest %s digest %s files %d" % (r["name"], r["source_digest"], r["digest"], r["file_count"]))'
    fi
    printf 'app-icon-sha256 %s\n' "$(shasum -a 256 "$tmp/Contents/Resources/Erlkonig.icns" | cut -d' ' -f1)"
    printf 'app-icon-crown-source-sha256 %s\n' "$(shasum -a 256 "$repo/ios/native/crates/erlkonig-crown/src/lib.rs" | cut -d' ' -f1)"
    printf 'app-icon-geometry exact production crown::frame(Duration::ZERO, None, false, false)\n'
    printf 'sha256-before-signing %s erlkonig\n' "$(shasum -a 256 "$tmp/Contents/MacOS/erlkonig" | cut -d' ' -f1)"
    printf 'lifecycle one resident app owner; same-executable connection-scoped stdio; no second backend or LaunchAgent\n'
} >"$tmp/Contents/Resources/provenance.txt"
xattr -cr "$tmp"
codesign --force --sign "$identity" --timestamp=none "$tmp"
codesign --verify --deep --strict "$tmp"
if [ -d "$tmp/Contents/Resources/rust-kits" ] && [ -n "$rust_kit_verifier" ]; then
    "$rust_kit_verifier" rust-kit verify --dir "$tmp/Contents/Resources/rust-kits" >/dev/null
fi
rm -rf "$app"
mv "$tmp" "$app"
rm -rf "$tmp_unsigned"
trap - EXIT
printf 'bundle: wrote %s\n' "$app"
