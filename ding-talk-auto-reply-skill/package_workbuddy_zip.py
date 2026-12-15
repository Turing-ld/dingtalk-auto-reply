#!/usr/bin/env python3
"""Package skill/dingtalk-auto-reply into a WorkBuddy-ready ZIP archive.

WorkBuddy requires SKILL.md to sit directly at the ZIP root (no wrapping top-level folder).
"""

from __future__ import annotations

import argparse
import sys
import zipfile
from pathlib import Path

EXCLUDE_NAMES = {".DS_Store", "Thumbs.db", "__pycache__"}
EXCLUDE_SUFFIXES = {".pyc", ".pyo", ".tmp", ".bak", ".log"}


def build_zip(skill_dir: Path, output_zip: Path) -> int:
    skill_dir = skill_dir.resolve()
    skill_md = skill_dir / "SKILL.md"
    if not skill_md.is_file():
        raise FileNotFoundError(f"缺少 SKILL.md：{skill_md}")

    output_zip.parent.mkdir(parents=True, exist_ok=True)
    count = 0
    with zipfile.ZipFile(output_zip, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
        for path in sorted(skill_dir.rglob("*")):
            if not path.is_file():
                continue
            rel = path.relative_to(skill_dir)
            if any(part in EXCLUDE_NAMES for part in rel.parts):
                continue
            if path.suffix.lower() in EXCLUDE_SUFFIXES:
                continue
            arcname = rel.as_posix()
            zf.write(path, arcname=arcname)
            count += 1
    return count


def main() -> int:
    root = Path(__file__).resolve().parent
    parser = argparse.ArgumentParser(description="Build WorkBuddy Skill ZIP package")
    parser.add_argument(
        "--skill-dir",
        type=Path,
        default=root / "dingtalk-auto-reply",
        help="Path to skill directory containing SKILL.md",
    )
    parser.add_argument(
        "--out",
        type=Path,
        default=root / "dingtalk-auto-reply-workbuddy.zip",
        help="Output ZIP file path",
    )
    args = parser.parse_args()
    count = build_zip(args.skill_dir, args.out)
    print(f"Packaged {count} files -> {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
