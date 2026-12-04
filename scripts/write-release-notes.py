#!/usr/bin/env python3
"""Write RELEASE_NOTES.md: short install section + GitHub auto-generated notes."""
import subprocess
import sys
from pathlib import Path

def main() -> int:
    if len(sys.argv) != 4:
        print("usage: write-release-notes.py <tag> <version> <owner/repo>", file=sys.stderr)
        return 2
    tag, version, repo = sys.argv[1], sys.argv[2], sys.argv[3]
    header = f"""## Install

Archives contain the `mcp2cli` binary, `README.md` and `LICENSE`. Checksums are in `SHA256SUMS` and in each archive's `.sha256` sidecar.

**Linux (x86_64, static musl):**
```sh
curl -fsSL "https://github.com/{repo}/releases/download/{tag}/mcp2cli-{version}-x86_64-unknown-linux-musl.tar.gz" | tar -xz
sudo install -m 755 mcp2cli-{version}-x86_64-unknown-linux-musl/mcp2cli /usr/local/bin/
```

**macOS (universal):**
```sh
curl -fsSL "https://github.com/{repo}/releases/download/{tag}/mcp2cli-{version}-universal-apple-darwin.tar.gz" | tar -xz
sudo install -m 755 mcp2cli-{version}-universal-apple-darwin/mcp2cli /usr/local/bin/
```

**Windows:** download `mcp2cli-{version}-x86_64-pc-windows-msvc.zip` (or the `aarch64` build) from the assets below and put `mcp2cli.exe` on your `PATH`.

Or: `curl -fsSL https://raw.githubusercontent.com/{repo}/{tag}/install.sh | sh -s -- --with-binary`

See the README for every target (including ARM Linux and per-arch macOS builds).
"""
    notes = subprocess.check_output(
        [
            "gh",
            "api",
            f"repos/{repo}/releases/generate-notes",
            "-f",
            f"tag_name={tag}",
            "--jq",
            ".body",
        ],
        text=True,
    )
    Path("RELEASE_NOTES.md").write_text(header + "\n" + notes)
    sys.stdout.write(header)
    return 0

if __name__ == "__main__":
    raise SystemExit(main())
