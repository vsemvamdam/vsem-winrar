"""Write a SHA-256 sidecar and build metadata for one finished package."""
import hashlib
import json
from pathlib import Path
import subprocess
import sys


def sha256(path):
    digest = hashlib.sha256()
    with path.open("rb") as src:
        for chunk in iter(lambda: src.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def main():
    package = Path(sys.argv[1])
    rustc = subprocess.check_output(["rustc", "-vV"], text=True)
    host = next(line[6:] for line in rustc.splitlines() if line.startswith("host: "))
    target = sys.argv[2] if len(sys.argv) > 2 else host
    manifest = {
        "package": package.name,
        "sha256": sha256(package),
        "commit": subprocess.check_output(["git", "rev-parse", "HEAD"], text=True).strip(),
        "cargo_lock_sha256": sha256(Path("Cargo.lock")),
        "rustc": rustc.splitlines()[0],
        "host": host,
        "target": target,
        "build": "native" if target == host else "cross",
    }
    with package.with_name(package.name + ".sha256").open("w", encoding="utf-8", newline="\n") as out:
        out.write(f"{manifest['sha256']}  {package.name}\n")
    package.with_name(package.name + ".json").write_text(
        json.dumps(manifest, indent=2) + "\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()
