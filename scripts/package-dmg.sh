#!/bin/sh
# Package an existing signed bundle; never build, re-sign, launch or install it.
set -eu
repo=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd -P)
app=
out=$repo/dist.noindex
kit_tool=
overwrite=false
usage() {
    printf 'Usage: scripts/package-dmg.sh --app /path/to/Erlkonig.app [--out DIR] [--kit-tool EXE] [--overwrite]\n'
    printf 'Creates a verified, development-only UDZO image. No signing or notarization.\n'
}
fail() { printf 'package-dmg: %s\n' "$*" >&2; exit 1; }
while [ $# -gt 0 ]; do
    case $1 in
        --app|--out|--kit-tool)
            [ $# -ge 2 ] && [ -n "$2" ] || fail "$1 requires a path"
            case $2 in --*) fail "$1 requires a path" ;; esac
            case $1 in
                --app) app=$2 ;;
                --out) out=$2 ;;
                --kit-tool) kit_tool=$2 ;;
            esac
            shift 2 ;;
        --overwrite) overwrite=true; shift ;;
        -h|--help) usage; exit 0 ;;
        *) fail "unknown argument: $1" ;;
    esac
done
[ "$(uname -s)" = Darwin ] || fail 'macOS is required'
[ -n "$app" ] || { usage >&2; fail '--app is required'; }
[ -d "$app" ] && [ ! -L "$app" ] || fail 'app must be a real bundle directory'
app=$(CDPATH= cd -- "$app" && pwd -P)
[ "$(basename -- "$app")" = Erlkonig.app ] || fail 'expected Erlkonig.app'
case "$app$out$kit_tool" in *'
'*) fail 'paths must not contain newlines' ;; esac
if [ -n "$kit_tool" ]; then
    [ -x "$kit_tool" ] && [ ! -d "$kit_tool" ] || fail "kit tool is not executable: $kit_tool"
    kit_tool=$(CDPATH= cd -- "$(dirname -- "$kit_tool")" && pwd -P)/$(basename -- "$kit_tool")
    case "$kit_tool" in "$app/"*) fail '--kit-tool must be outside --app' ;; esac
fi
for tool in ditto hdiutil codesign plutil lipo otool python3 shasum; do
    command -v "$tool" >/dev/null || fail "missing tool: $tool"
done
plist=$app/Contents/Info.plist
plutil -lint "$plist" >/dev/null
version=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleShortVersionString' "$plist")
build=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleVersion' "$plist")
minimum=$(/usr/libexec/PlistBuddy -c 'Print :LSMinimumSystemVersion' "$plist")
for value in "$version" "$build" "$minimum"; do
    case $value in ''|*[!0-9A-Za-z._-]*) fail 'unsafe or missing bundle version' ;; esac
done
[ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIdentifier' "$plist")" = ai.erlkonig.app ] || fail 'unexpected bundle identifier'
[ "$(/usr/libexec/PlistBuddy -c 'Print :CFBundleExecutable' "$plist")" = erlkonig ] || fail 'unexpected executable'
binary=$app/Contents/MacOS/erlkonig
[ -x "$binary" ] || fail 'missing executable'
arch=$(lipo -archs "$binary")
[ "$arch" = arm64 ] || fail "only arm64 is supported (found: $arch)"
deployment=$(otool -l "$binary" | awk '/LC_BUILD_VERSION/{block=1} block && $1 == "minos" {print $2; exit}')
[ -n "$deployment" ] || fail 'missing Mach-O deployment target'
name=Erlkonig-$version-$build-macos-$arch-development.dmg
# Fail closed on extra resources, including personal plugin caches or user state.
# The hidden provider manifest directories below are intentional source templates.
python3 -I - "$app" "$repo/notices" <<'PY'
import hashlib, json, pathlib, stat, sys
app = pathlib.Path(sys.argv[1])
notices = pathlib.Path(sys.argv[2])
files = {
    "Contents/Info.plist", "Contents/PkgInfo", "Contents/MacOS/erlkonig",
    "Contents/_CodeSignature/CodeResources", "Contents/Resources/Erlkonig.icns",
    "Contents/Resources/provenance.txt",
}
plugin_files = {"README.md", ".codex-plugin/plugin.json", ".claude-plugin/plugin.json",
                "skills/faculties/SKILL.md", "vibe/README.md", "vibe/plugin.json"}
files |= {"Contents/Resources/plugin/" + p for p in plugin_files}
# Trust the selected source notice manifest, never a modified bundled manifest.
# Supporting evidence has exact source bytes too; neither side may add files.
notice_files = {"manifest.json", "README.txt", "asset-evidence.json"}
assert notices.is_dir() and not notices.is_symlink(), "invalid source notice directory"
for path in notices.rglob("*"):
    mode = path.lstat().st_mode
    assert not stat.S_ISLNK(mode), "unexpected source notice symlink"
    assert stat.S_ISDIR(mode) or stat.S_ISREG(mode), "unexpected source notice type"
manifest = json.loads((notices / "manifest.json").read_text())
for item in manifest["files"]:
    relative = item["path"]
    path = pathlib.PurePosixPath(relative)
    assert not path.is_absolute() and ".." not in path.parts and str(path) == relative, "invalid notice path"
    assert relative not in notice_files, "duplicate notice path"
    notice_files.add(relative)
    assert hashlib.sha256((notices / relative).read_bytes()).hexdigest() == item["sha256"], f"source notice hash mismatch: {relative}"
notice_dirs = {str(parent) for p in notice_files for parent in pathlib.PurePosixPath(p).parents if str(parent) != "."}
seen_notices = set()
for path in notices.rglob("*"):
    relative, mode = str(path.relative_to(notices)), path.lstat().st_mode
    assert not stat.S_ISLNK(mode), f"unexpected source notice symlink: {relative}"
    if stat.S_ISDIR(mode):
        assert relative in notice_dirs, f"unexpected source notice directory: {relative}"
    else:
        assert stat.S_ISREG(mode) and relative in notice_files, f"unexpected source notice file: {relative}"
        seen_notices.add(relative)
assert seen_notices == notice_files, "missing source notices"
files |= {"Contents/Resources/notices/" + p for p in notice_files}
rust_kits_dir = app / "Contents/Resources/rust-kits"
kit_manifests = {}
if rust_kits_dir.exists() or rust_kits_dir.is_symlink():
    mode = rust_kits_dir.lstat().st_mode
    assert not stat.S_ISLNK(mode) and stat.S_ISDIR(mode), "invalid rust-kits directory"
    kit_dirs = sorted(rust_kits_dir.iterdir())
    assert kit_dirs, "empty rust-kits directory"
    for kit_dir in kit_dirs:
        kmode = kit_dir.lstat().st_mode
        assert not stat.S_ISLNK(kmode) and stat.S_ISDIR(kmode), f"unexpected rust-kits entry: {kit_dir.name}"
        mpath = kit_dir / "kit.json"
        assert mpath.exists() and not mpath.is_symlink() and mpath.is_file(), f"missing kit.json: {kit_dir.name}"
        manifest = json.loads(mpath.read_text())
        assert manifest.get("schema_version") == 1, f"unsupported kit schema_version: {kit_dir.name}"
        assert manifest.get("name") == kit_dir.name, f"kit name mismatch: {kit_dir.name}"
        assert manifest.get("target") == "aarch64-apple-darwin", f"unexpected kit target: {manifest.get('target')}"
        kit_manifests[kit_dir.name] = manifest
        files.add(f"Contents/Resources/rust-kits/{kit_dir.name}/kit.json")
        declared = set()
        for entry in manifest.get("files", []):
            fname = entry["file_name"]
            assert "/" not in fname and "\\" not in fname and fname not in {"", ".", ".."} and not fname.startswith("."), f"invalid kit file name: {fname}"
            assert fname.endswith((".rlib", ".dylib")), f"unexpected kit file extension: {fname}"
            assert fname not in declared, f"duplicate kit file: {fname}"
            declared.add(fname)
            files.add(f"Contents/Resources/rust-kits/{kit_dir.name}/{fname}")
optional = {"Contents/Resources/binary-provenance.txt"}
dirs = {str(parent) for p in files for parent in pathlib.PurePath(p).parents if str(parent) != "."}
seen = set()
for p in app.rglob("*"):
    rel, mode = str(p.relative_to(app)), p.lstat().st_mode
    assert not stat.S_ISLNK(mode), f"unexpected bundle symlink: {rel}"
    if stat.S_ISDIR(mode):
        assert rel in dirs, f"unexpected bundle directory: {rel}"
    else:
        assert stat.S_ISREG(mode) and rel in files | optional, f"unexpected bundle file: {rel}"
        seen.add(rel)
assert files <= seen, f"missing bundle files: {sorted(files - seen)}"
for relative in notice_files:
    assert (app / "Contents/Resources/notices" / relative).read_bytes() == (notices / relative).read_bytes(), f"not the source notice: {relative}"
if kit_manifests:
    prov_lines = (app / "Contents/Resources/provenance.txt").read_text().splitlines()
    recorded = {}
    for line in prov_lines:
        if line.startswith("rust-kit "):
            parts = line.split()
            assert len(parts) == 8 and parts[2] == "source-digest" and parts[4] == "digest" and parts[6] == "files", f"malformed rust-kit provenance line: {line}"
            recorded[parts[1]] = (parts[3], parts[5], int(parts[7]))
    for kname, manifest in kit_manifests.items():
        assert kname in recorded, f"provenance.txt missing rust-kit entry for {kname}"
        rec_sd, rec_d, rec_n = recorded[kname]
        assert rec_sd == manifest["source_digest"], f"provenance source-digest mismatch for {kname}"
        assert rec_d == manifest["digest"], f"provenance digest mismatch for {kname}"
        assert rec_n == len(manifest["files"]), f"provenance file count mismatch for {kname}"
PY
for file in README.md .codex-plugin/plugin.json .claude-plugin/plugin.json skills/faculties/SKILL.md vibe/README.md vibe/plugin.json; do
    cmp -s "$app/Contents/Resources/plugin/$file" "$repo/plugin/$file" || fail "not the source plugin template: $file"
done
codesign --verify --deep --strict "$app"
if [ -d "$app/Contents/Resources/rust-kits" ]; then
    [ -n "$kit_tool" ] || fail '--kit-tool (outside --app) is required to verify Contents/Resources/rust-kits'
    "$kit_tool" rust-kit verify --dir "$app/Contents/Resources/rust-kits" >/dev/null
fi
if [ -d "$out" ]; then
    out=$(CDPATH= cd -- "$out" && pwd -P)
else
    [ ! -e "$out" ] && [ ! -L "$out" ] || fail 'output is not a directory'
    # Resolve before mkdir: even a new output child must not modify the app.
    parent=$(CDPATH= cd -- "$(dirname -- "$out")" && pwd -P) || fail 'output parent directory must exist'
    out=$parent/$(basename -- "$out")
fi
case "$out/" in "$app/"*) fail 'output must not be inside the app' ;; esac
[ -d "$out" ] || mkdir "$out"
[ -w "$out" ] || fail 'output directory is not writable'
destination=$out/$name
check_destination() {
    if [ -e "$destination" ] || [ -L "$destination" ]; then
        [ "$overwrite" = true ] || fail "output exists; use --overwrite explicitly: $destination"
        [ -f "$destination" ] && [ ! -L "$destination" ] || fail 'output is not a regular file'
    fi
}
check_destination
work=$(mktemp -d "$out/.erlkonig-dmg.XXXXXX")
mountpoint=$work/mount
mount_attempted=false
cleanup() {
    status=$?
    trap - EXIT HUP INT TERM
    if [ "$mount_attempted" = true ] && mount | grep -Fq " on $mountpoint "; then
        if ! hdiutil detach "$mountpoint"; then
            hdiutil detach -force "$mountpoint" || {
                printf 'package-dmg: detach failed; retained owned work directory: %s\n' "$work" >&2
                exit 1
            }
        fi
    fi
    rm -rf "$work"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM
mkdir "$work/stage" "$mountpoint"
ditto "$app" "$work/stage/Erlkonig.app"
ln -s /Applications "$work/stage/Applications"
codesign --verify --deep --strict "$work/stage/Erlkonig.app"
diff -qr "$app" "$work/stage/Erlkonig.app"
hdiutil create -quiet -fs HFS+ -format UDZO -volname "Erlkonig $version" -srcfolder "$work/stage" "$work/image.dmg"
hdiutil verify -quiet "$work/image.dmg"
mount_attempted=true
hdiutil attach -readonly -nobrowse -mountpoint "$mountpoint" -plist "$work/image.dmg" >"$work/attach.plist"
python3 -I - "$mountpoint" <<'PY'
import pathlib, sys
root = pathlib.Path(sys.argv[1])
# HFS+ may add its own housekeeping directories; none is distributed user data.
system = {".HFS+ Private Directory Data\r", ".Spotlight-V100", ".fseventsd", ".Trashes"}
assert {p.name for p in root.iterdir()} - system == {"Erlkonig.app", "Applications"}, "unexpected DMG root contents"
link = root / "Applications"
assert link.is_symlink() and str(link.readlink()) == "/Applications", "invalid Applications link"
assert (root / "Erlkonig.app").is_dir() and not (root / "Erlkonig.app").is_symlink(), "invalid app payload"
PY
diff -qr "$app" "$mountpoint/Erlkonig.app"
codesign --verify --deep --strict "$mountpoint/Erlkonig.app"
if [ -d "$mountpoint/Erlkonig.app/Contents/Resources/rust-kits" ]; then
    "$kit_tool" rust-kit verify --dir "$mountpoint/Erlkonig.app/Contents/Resources/rust-kits" >/dev/null
fi
hdiutil detach "$mountpoint"
mount_attempted=false
check_destination
if [ "$overwrite" = true ]; then
    mv -f "$work/image.dmg" "$destination"
else
    # Atomic no-clobber publication, including a competing packager's output.
    ln "$work/image.dmg" "$destination"
fi
printf 'package-dmg: verified and wrote %s\n' "$destination"
printf 'version=%s build=%s architecture=%s min-macOS=%s Mach-O-minOS=%s format=UDZO\n' "$version" "$build" "$arch" "$minimum" "$deployment"
shasum -a 256 "$destination"
printf 'Development image only: existing app signature preserved; DMG unsigned and not notarized.\n'
