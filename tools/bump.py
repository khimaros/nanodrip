"""file-only version bumper for nanodrip (defaults to minor bump, no git mutations)."""

import argparse
import pathlib
import re
import sys
import tomllib

SEMVER_RE = re.compile(r"^([0-9]+)\.([0-9]+)\.([0-9]+)$")
CARGO_VER_RE = re.compile(r'(?m)^(\s*version\s*=\s*")([0-9]+\.[0-9]+\.[0-9]+)(")')
LOCK_NAME_RE = re.compile(r'(?m)^name\s*=\s*"([^"]+)"')
LOCK_SOURCE_RE = re.compile(r"(?m)^source\s*=")
LOCK_VER_RE = re.compile(r'(?m)^(version\s*=\s*")([0-9]+\.[0-9]+\.[0-9]+)(")')


def compute_next_version(current: str, level: str, explicit: str | None) -> str:
    """compute target X.Y.Z version from current version, level (minor default), or explicit."""
    if explicit:
        clean = explicit.lstrip("v")
        if not SEMVER_RE.match(clean):
            raise ValueError(f"invalid version {explicit!r}; expected X.Y.Z")
        return clean
    m = SEMVER_RE.match(current)
    if not m:
        raise ValueError(f"cannot parse current version {current!r}")
    major, minor, patch = int(m.group(1)), int(m.group(2)), int(m.group(3))
    if level == "major":
        return f"{major + 1}.0.0"
    if level == "minor":
        return f"{major}.{minor + 1}.0"
    if level == "patch":
        return f"{major}.{minor}.{patch + 1}"
    raise ValueError(f"unknown level {level!r}; expected patch, minor, or major")


def local_cargo_package_names(directory: pathlib.Path) -> set[str]:
    """collect package names from Cargo.toml and any workspace member Cargo.toml files."""
    names: set[str] = set()
    root_toml = directory / "Cargo.toml"
    if not root_toml.is_file():
        return names
    data = tomllib.loads(root_toml.read_text(encoding="utf-8"))
    pkg = data.get("package")
    if isinstance(pkg, dict) and isinstance(pkg.get("name"), str):
        names.add(pkg["name"])
    ws = data.get("workspace")
    if isinstance(ws, dict):
        for pattern in ws.get("members", []):
            for member_dir in directory.glob(str(pattern)):
                member_toml = member_dir / "Cargo.toml"
                if member_toml.is_file():
                    mdata = tomllib.loads(member_toml.read_text(encoding="utf-8"))
                    mpkg = mdata.get("package")
                    if isinstance(mpkg, dict) and isinstance(mpkg.get("name"), str):
                        names.add(mpkg["name"])
    return names


def set_manifest_version(path: pathlib.Path, new_ver: str) -> str:
    """update the first semver version field in a Cargo.toml and return the previous version."""
    text = path.read_text(encoding="utf-8")
    m = CARGO_VER_RE.search(text)
    if not m:
        raise ValueError(f'no version = "X.Y.Z" found in {path}')
    old_ver = m.group(2)
    updated = CARGO_VER_RE.sub(rf"\g<1>{new_ver}\g<3>", text, count=1)
    path.write_text(updated, encoding="utf-8")
    return old_ver


def patch_cargo_lock(lock_path: pathlib.Path, local_names: set[str], new_ver: str) -> None:
    """update version only in local [[package]] blocks (no source =) of Cargo.lock."""
    if not lock_path.is_file():
        return
    text = lock_path.read_text(encoding="utf-8")
    parts = re.split(r"(?m)(?=^\[\[package\]\]\s*$)", text)
    out: list[str] = []
    for block in parts:
        if block.startswith("[[package]]") and not LOCK_SOURCE_RE.search(block):
            nm = LOCK_NAME_RE.search(block)
            if nm and (not local_names or nm.group(1) in local_names):
                block = LOCK_VER_RE.sub(rf"\g<1>{new_ver}\g<3>", block, count=1)
        out.append(block)
    lock_path.write_text("".join(out), encoding="utf-8")


def bump_repo(root: pathlib.Path, level: str, explicit: str | None) -> tuple[str, str]:
    """bump workspace and firmware Cargo.toml versions and patch local Cargo.lock blocks."""
    ws_toml = root / "Cargo.toml"
    text = ws_toml.read_text(encoding="utf-8")
    m = CARGO_VER_RE.search(text)
    if not m:
        raise ValueError('no version = "X.Y.Z" found in Cargo.toml')
    old_ver = m.group(2)
    new_ver = compute_next_version(old_ver, level, explicit)
    fw_dir = root / "firmware"
    local_names = local_cargo_package_names(root) | local_cargo_package_names(fw_dir)
    set_manifest_version(ws_toml, new_ver)
    if (fw_dir / "Cargo.toml").is_file():
        set_manifest_version(fw_dir / "Cargo.toml", new_ver)
    patch_cargo_lock(root / "Cargo.lock", local_names, new_ver)
    patch_cargo_lock(fw_dir / "Cargo.lock", local_names, new_ver)
    return old_ver, new_ver


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="bump nanodrip version (file-only, no git mutations).")
    parser.add_argument("--root", type=pathlib.Path, default=pathlib.Path.cwd())
    parser.add_argument("--level", choices=("patch", "minor", "major"), default="minor")
    parser.add_argument("--version", default=None, help="explicit target version X.Y.Z")
    args = parser.parse_args(argv)

    old_v, new_v = bump_repo(args.root.resolve(), args.level, args.version)
    print(f"bumped version: {old_v} -> {new_v}")
    print("next steps (after reviewing git diff and running make precommit):")
    print(f'  git commit -am "release v{new_v}" && git tag v{new_v} && git push && git push origin v{new_v}')
    return 0


if __name__ == "__main__":
    sys.exit(main())
