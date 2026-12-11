"""Package a release binary without local configuration, caches, or credentials."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import shutil
import tarfile
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", type=Path)
    parser.add_argument("--native-dir", type=Path)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    system = "windows" if os.name == "nt" else "linux"
    binary = args.binary or ROOT / "target/release" / (
        "jmapi-rust.exe" if os.name == "nt" else "jmapi-rust"
    )
    output = args.output or ROOT / "dist" / f"jmapi-rust-{system}-{platform.machine().lower()}"
    if not binary.is_file():
        parser.error("Build the release binary first, or provide --binary")
    output.mkdir(parents=True, exist_ok=False)
    shutil.copy2(binary, output / binary.name)
    shutil.copy2(ROOT / "option.example.yml", output / "option.example.yml")
    launcher = "jmapi.bat" if os.name == "nt" else "jmapi.sh"
    shutil.copy2(ROOT / launcher, output / launcher)
    if os.name != "nt":
        (output / launcher).chmod(0o755)
        (output / binary.name).chmod(0o755)
    if args.native_dir:
        native = output / "native"
        native.mkdir()
        for file in args.native_dir.iterdir():
            name = file.name.lower()
            if file.is_file() and (
                name.endswith(".dll")
                or ".so" in name
                or name.endswith(".dylib")
                or name.startswith(("license", "copying", "copyright"))
            ):
                shutil.copy2(file, native / file.name)
    files = [
        {
            "path": p.relative_to(output).as_posix(),
            "sha256": hashlib.sha256(p.read_bytes()).hexdigest(),
        }
        for p in sorted(output.rglob("*"))
        if p.is_file()
    ]
    (output / "manifest.json").write_text(
        json.dumps({"platform": system, "files": files}, indent=2), encoding="utf-8"
    )
    if os.name == "nt":
        archive = Path(str(output) + ".zip")
        with zipfile.ZipFile(archive, "x", compression=zipfile.ZIP_DEFLATED) as stream:
            for file in output.rglob("*"):
                if file.is_file():
                    stream.write(file, output.name + "/" + file.relative_to(output).as_posix())
    else:
        archive = Path(str(output) + ".tar.gz")
        with tarfile.open(archive, "x:gz") as stream:
            stream.add(output, arcname=output.name)
    print(archive)


if __name__ == "__main__":
    main()
