"""Collect the exact Cargo dependency manifest and upstream notices for distribution."""
from pathlib import Path
import json
import subprocess
import sys

target = sys.argv[1]
metadata = json.loads(subprocess.check_output([
    "cargo", "metadata", "--locked", "--format-version", "1", "--filter-platform", target
]))
texts = {}
packages = []
for pkg in sorted(metadata["packages"], key=lambda p: p["name"]):
    if not pkg["source"]:
        continue
    base = Path(pkg["manifest_path"]).parent
    label = pkg["name"] + " " + pkg["version"]
    packages.append(f"{label} | {pkg['license']} | https://crates.io/crates/{pkg['name']}/{pkg['version']}")
    for file in sorted(base.rglob("*")):
        if not file.name.lower().startswith(("license", "licence", "copyright", "notice", "copying", "unlicense", "ofl.txt", "ufl.txt", "hack-regular.txt", "emoji-icon-font-mit-license")):
            continue
        if file.is_file() and file.stat().st_size <= 200_000:
            data = file.read_text(encoding="utf-8", errors="replace").strip()
            if data:
                texts.setdefault(data, set()).add(label)
print("VSEM WinRAR / Cargo dependencies / " + target)
print("\n".join(packages))
for text, sources in texts.items():
    print("\n" + "=" * 70)
    print(", ".join(sorted(sources)))
    print(text)
