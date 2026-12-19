"""Plan, build and validate one skill release. Requires Python 3.11+."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import tomllib
from zipfile import ZipFile, ZIP_DEFLATED

from package_manifest import package_files

ROOT = Path(__file__).resolve().parents[1]
TARGETS = {
    "linux-x86_64-musl": "x86_64-unknown-linux-musl",
    "linux-aarch64-musl": "aarch64-unknown-linux-musl",
    "darwin-aarch64": "aarch64-apple-darwin",
    "darwin-x86_64": "x86_64-apple-darwin",
}
VERSION = r"(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)\.(?:0|[1-9]\d*)"


def plan(name: str, tag: str | None = None) -> dict:
    if not re.fullmatch(r"[a-z0-9][a-z0-9_-]*", name):
        raise ValueError("Invalid skill directory name")
    directory = Path("skills") / name
    manifest = tomllib.loads((directory / "skill.toml").read_text())
    version = manifest["version"]
    if not re.fullmatch(VERSION, version) or not re.fullmatch(VERSION, manifest["min_server_version"]):
        raise ValueError("Expected major.minor.patch versions")
    if tag is not None and tag != f"{name}-v{version}":
        raise ValueError(f"Tag does not match {directory}/skill.toml")
    entry = Path(manifest["entrypoint"])
    if entry.is_absolute() or ".." in entry.parts:
        raise ValueError("Invalid entrypoint")
    ui = manifest.get("ui_dir")
    if ui and not (directory / ui / "index.html").is_file():
        raise ValueError(f"Missing {ui}/index.html")
    runtime = manifest.get("runtime")
    if runtime == "python":
        if not (directory / entry).is_file():
            raise ValueError(f"Missing {entry}")
        prefix = manifest["id"]
        targets = {"any": ""}
    elif runtime is None:
        cargo_manifest = tomllib.loads((directory / "Cargo.toml").read_text())
        package = cargo_manifest["package"]
        prefix = package["name"]
        extra_files = [path.as_posix() for path in package_files(directory)]
        targets = TARGETS
    else:
        raise ValueError(f"Unsupported runtime {runtime}")
    if not re.fullmatch(r"[a-z0-9][a-z0-9_-]*", prefix):
        raise ValueError("Invalid asset prefix")
    return {
        "skill": name,
        "matrix": {"include": [{"platform": k, "target": v} for k, v in targets.items()]},
        "assets": {k: f"{prefix}-{k}.zip" for k in targets},
        "min_server_version": manifest["min_server_version"],
        "prefix": prefix,
        "entry": str(entry),
        "ui": ui,
        "files": extra_files if runtime is None else [],
    }


def build(info: dict, platform: str, output: Path) -> None:
    directory = Path("skills") / info["skill"]
    entry = Path(info["entry"])
    files = {}
    if platform not in info["assets"]:
        raise ValueError(f"Unsupported platform {platform}")
    if platform == "any":
        # Ship tracked assets only, never the local virtualenv or credentials.
        names = subprocess.check_output(["git", "ls-files", "-z", "--", directory])
        for name in names.decode().split("\0"):
            if name:
                path = Path(name)
                files[path.relative_to(directory)] = path
    else:
        target = TARGETS[platform]
        subprocess.run(["cargo", "zigbuild", "--locked", "--release", "-p", info["prefix"],
                        "--bin", entry.name, "--target", target], check=True)
        binary = Path(os.environ.get("CARGO_TARGET_DIR", "target")) / target / "release" / entry.name
        description = subprocess.check_output(["file", "-b", binary], text=True)
        print(description.strip())
        if platform.startswith("darwin-"):
            arch = "arm64" if platform == "darwin-aarch64" else "x86_64"
            if "Mach-O" not in description or arch not in description:
                raise ValueError(f"Wrong binary for {platform}")
        files[entry] = binary
        files[Path("skill.toml")] = directory / "skill.toml"
        for relative in info["files"]:
            path = Path(relative)
            files[path] = directory / path
        if info["ui"]:
            for path in (directory / info["ui"]).rglob("*"):
                if path.is_file() and path.name != ".DS_Store":
                    files[path.relative_to(directory)] = path
    if entry not in files or Path("skill.toml") not in files:
        raise ValueError("Missing tracked entrypoint or manifest")
    output.mkdir(parents=True, exist_ok=True)
    with ZipFile(output / info["assets"][platform], "w", ZIP_DEFLATED) as archive:
        for dest, path in sorted(files.items()):
            if path.is_symlink() or dest.is_absolute() or ".." in dest.parts:
                raise ValueError(f"Invalid archive path {path}")
            archive.write(path, dest)


def main():
    os.chdir(ROOT)
    parser = argparse.ArgumentParser()
    parser.add_argument("command", choices=["plan", "build", "checksums", "check"])
    parser.add_argument("--skill")
    parser.add_argument("--tag")
    parser.add_argument("--platform")
    parser.add_argument("--out", type=Path, default=Path("dist"))
    args = parser.parse_args()
    if args.command == "check":
        for manifest in sorted(Path("skills").glob("*/skill.toml")):
            print(plan(manifest.parent.name)["assets"])
        return
    name = args.skill or (args.tag or "").rsplit("-v", 1)[0]
    info = plan(name, args.tag)
    if args.command == "plan":
        print(json.dumps(info))
        if "GITHUB_OUTPUT" in os.environ:
            with open(os.environ["GITHUB_OUTPUT"], "a") as out:
                for key in ("skill", "matrix", "assets", "min_server_version"):
                    value = info[key]
                    print(f"{key}={json.dumps(value) if isinstance(value, dict) else value}", file=out)
    elif args.command == "build":
        build(info, args.platform or "any", args.out)
    else:
        expected = set(info["assets"].values())
        if expected != {p.name for p in args.out.glob("*.zip")}:
            raise ValueError("Unexpected or missing release ZIPs")
        with (args.out / "checksums.txt").open("w") as out:
            for asset in sorted(expected):
                digest = hashlib.sha256((args.out / asset).read_bytes()).hexdigest()
                print(f"{digest}  {asset}", file=out)


if __name__ == "__main__":
    main()
