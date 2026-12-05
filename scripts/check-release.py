#!/usr/bin/env python3
"""Manage release versions before building or publishing (Python 3.11+)."""
import argparse
import contextlib
import pathlib
import plistlib
import re
import stat
import sys
import tempfile
import tomllib

ROOT = pathlib.Path(__file__).resolve().parent.parent
CRATES = ("forwiroh", "forwiroh-cli")
PLISTS = (
    "apps/ios/Forwiroh/Info.plist",
    "apps/ios/PacketTunnel/Info.plist",
    "apps/macos/Forwiroh/Info.plist",
)
ANDROID = "apps/android/app/build.gradle"
GTK = "apps/gtk/meson.build"
STABLE_VERSION = re.compile(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}")

# Match only the value to replace, keeping the surrounding file formatting.
WORKSPACE_VERSION = (
    r'^\[workspace\.package\][ \t]*\r?\n(?:^(?![ \t]*\[)[^\n]*\n)*?'
    r'^[ \t]*version[ \t]*=[ \t]*"([^"\r\n]+)"'
)
PLIST_VERSION = r"<key>CFBundleShortVersionString</key>\s*<string>([^<]+)</string>"
ANDROID_VERSION = r"^[ \t]*versionName[ \t]+'([^'\r\n]+)'"
ANDROID_CODE = r"^[ \t]*versionCode[ \t]+([1-9][0-9]*)[ \t]*(?://[^\r\n]*)?\r?$"
GTK_VERSION = r"^project\([^)]*?\bversion:[ \t]*'([^'\r\n]+)'"


def version_field(path, source, pattern):
    matches = list(re.finditer(pattern, source, re.MULTILINE))
    if len(matches) != 1:
        sys.exit(f"{path}: expected one version field matching {pattern!r}")
    return matches[0]


def set_version(current, requested):
    version = requested.removeprefix("v")
    if not STABLE_VERSION.fullmatch(version):
        sys.exit("VERSION must be X.Y.Z or vX.Y.Z")

    fields = {
        "Cargo.toml": [WORKSPACE_VERSION],
        "Cargo.lock": [
            rf'^\[\[package\]\]\r?\nname = "{name}"\r?\nversion = "([^"\r\n]+)"(?!\r?\nsource = )'
            for name in CRATES
        ],
        **{path: [PLIST_VERSION] for path in PLISTS},
        GTK: [GTK_VERSION],
        ANDROID: [ANDROID_VERSION],
    }
    changes = {}
    for path, patterns in fields.items():
        file = ROOT / path
        source = file.read_bytes().decode("utf-8")
        updated = source
        for pattern in patterns:
            start, end = version_field(path, updated, pattern).span(1)
            updated = updated[:start] + version + updated[end:]
        if path == ANDROID and updated != source:
            code = version_field(path, updated, ANDROID_CODE)
            updated = updated[:code.start(1)] + str(int(code[1]) + 1) + updated[code.end(1):]
        if updated != source:
            changes[file] = updated

    # Prepare the replacements before installing them. Android's name and code
    # are replaced together, so retrying the same version won't bump it twice.
    with contextlib.ExitStack() as cleanup:
        staged = []
        for file, updated in changes.items():
            with tempfile.NamedTemporaryFile(dir=file.parent, prefix=f".{file.name}.", delete=False) as pending:
                temporary = pathlib.Path(pending.name)
                cleanup.callback(temporary.unlink, missing_ok=True)
                pending.write(updated.encode("utf-8"))
            temporary.chmod(stat.S_IMODE(file.stat().st_mode))
            staged.append((temporary, file))
        for temporary, file in staged:
            temporary.replace(file)

    if current != version:
        print(f"{current} -> {version}")
    elif changes:
        print(f"Synchronized release versions at {version}")
    else:
        print(f"Already at {version}")
    notes = ROOT / "docs/releases" / f"{version}.md"
    if not notes.is_file():
        print(f"Add {notes.relative_to(ROOT)}, then run ./version.sh --check")


def check_release(version, tag):
    if not STABLE_VERSION.fullmatch(version):
        sys.exit(f"Expected a stable semantic version, got {version!r}")
    if tag is not None and tag.removeprefix("v") != version:
        sys.exit(f"Tag {tag!r} does not match Cargo.toml version {version}")

    locked = {
        package["name"]: package["version"]
        for package in tomllib.loads((ROOT / "Cargo.lock").read_text())["package"]
        if "source" not in package
    }
    versions = {}
    for name in CRATES:
        if name not in locked:
            sys.exit(f"Cargo.lock: missing workspace package {name}")
        versions[f"Cargo.lock: {name}"] = locked[name]
    for path in PLISTS:
        versions[path] = plistlib.loads((ROOT / path).read_bytes())["CFBundleShortVersionString"]
    for path, pattern in ((ANDROID, ANDROID_VERSION), (GTK, GTK_VERSION)):
        versions[path] = version_field(path, (ROOT / path).read_text(), pattern)[1]
    for path, actual in versions.items():
        if actual != version:
            sys.exit(f"{path}: expected {version}, got {actual}")

    notes = ROOT / "docs/releases" / f"{version}.md"
    if not notes.is_file():
        sys.exit(f"Missing release notes: {notes.relative_to(ROOT)}")
    print(f"Release {version}: versions and release notes agree")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--show", action="store_true", help="print the workspace version")
    mode.add_argument("--set", metavar="VERSION", help="update the release version")
    mode.add_argument("tag", nargs="?", help="check the release and match this tag")
    args = parser.parse_args()

    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]["version"]
    if args.show:
        print(version)
    elif args.set is not None:
        set_version(version, args.set)
    else:
        check_release(version, args.tag)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError) as error:
        sys.exit(str(error))
