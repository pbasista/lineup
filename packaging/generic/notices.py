"""Collect notices from the exact sources used for a static Linux build."""

from collections import defaultdict
import json
from pathlib import Path
import subprocess
import sys

import ziglang


target, output = sys.argv[1:]
output = Path(output)
metadata = json.loads(subprocess.check_output([
    "cargo", "metadata", "--locked", "--format-version=1", "--filter-platform", target,
]))
texts = defaultdict(list)
for package in metadata["packages"]:
    if package["source"] is None:
        continue
    root = Path(package["manifest_path"]).parent
    label = f"{package['name']} {package['version']} ({package['license']})"
    files = [p for p in root.iterdir() if p.name.upper().startswith(
        ("LICENSE", "LICENCE", "COPYING", "COPYRIGHT", "NOTICE")) and p.is_file()]
    if (root / "LICENSES").is_dir():
        files.extend(p for p in (root / "LICENSES").rglob("*") if p.is_file())
    if not files:
        # These crates omit the license text from the crates.io archive.
        if package["name"] not in {"cx448", "include_dir", "include_dir_macros"}:
            raise SystemExit(f"No license file found for {label}")
        texts["See the accompanying copyright file."].append(label)
    for path in sorted(files):
        texts[path.read_text(encoding="utf-8").strip()].append(label)

with (output / "cargo-notices.txt").open("w", encoding="utf-8") as notices:
    for text, crates in texts.items():
        print(*sorted(crates), sep="\n", file=notices)
        print(f"\n{text}\n\n", file=notices)

sysroot = Path(subprocess.check_output(["rustc", "--print", "sysroot"], text=True).strip())
for src, name in [(sysroot / "share/doc/rust/COPYRIGHT-library.html", "rust-library.html"),
                  (Path(ziglang.__file__).parent / "lib/libc/musl/COPYRIGHT", "musl-copyright.txt")]:
    (output / name).write_bytes(src.read_bytes())
