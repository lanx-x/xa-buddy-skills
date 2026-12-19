"""Read and apply Rust skill package file declarations from Cargo metadata."""
import argparse
from pathlib import Path, PurePosixPath
import shutil
import subprocess
import tomllib

ROOT = Path(__file__).resolve().parents[1]


def package_files(skill_dir: Path) -> list[PurePosixPath]:
    skill_dir = skill_dir.resolve()
    cargo_file = skill_dir / "Cargo.toml"
    cargo = tomllib.loads(cargo_file.read_text())
    metadata = cargo.get("package", {}).get("metadata", {}).get("xa-buddy-skills", {})
    declared = metadata.get("files", [])
    if not isinstance(declared, list) or any(not isinstance(item, str) for item in declared):
        raise ValueError(f"{cargo_file}: package.metadata.xa-buddy-skills.files must be an array of paths")

    relative_dir = skill_dir.relative_to(ROOT)
    tracked = subprocess.check_output(
        ["git", "ls-files", "-z", "--", relative_dir], cwd=ROOT
    ).decode().split("\0")
    tracked = {Path(name).relative_to(relative_dir).as_posix() for name in tracked if name}

    result = []
    seen = set()
    for raw in declared:
        path = PurePosixPath(raw)
        if (not raw or "\\" in raw or path.is_absolute()
                or any(part in ("", ".", "..") for part in path.parts)):
            raise ValueError(f"{cargo_file}: unsafe package file path {raw!r}")
        normalized = path.as_posix()
        if normalized in seen:
            raise ValueError(f"{cargo_file}: duplicate package file {raw!r}")
        seen.add(normalized)
        source = skill_dir.joinpath(*path.parts)
        if not source.resolve().is_relative_to(skill_dir) or source.is_symlink():
            raise ValueError(f"{cargo_file}: package file escapes skill directory: {raw!r}")
        if not source.is_file():
            raise ValueError(f"{cargo_file}: package file does not exist: {raw!r}")
        if normalized not in tracked:
            raise ValueError(f"{cargo_file}: package file is not tracked by git: {raw!r}")
        result.append(path)
    return result


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("skill_dir", type=Path)
    parser.add_argument("destination", type=Path)
    args = parser.parse_args()
    for relative in package_files(args.skill_dir):
        source = args.skill_dir / Path(*relative.parts)
        target = args.destination / Path(*relative.parts)
        target.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(source, target)


if __name__ == "__main__":
    main()
