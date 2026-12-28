#!/usr/bin/env python3
"""Check local inline links, ATX heading anchors and fenced sh examples offline."""

import re
import subprocess
from pathlib import Path
from urllib.parse import unquote, urlsplit

ROOT = Path(__file__).resolve().parents[1]


def main():
    pages = [ROOT / "README.md", ROOT / "AGENTS.md"]
    pages.extend(sorted((ROOT / "docs").rglob("*.md")))
    pages.extend(sorted((ROOT / ".agents/skills").glob("*/SKILL.md")))
    headings = {}
    links = []
    errors = []

    for page in pages:
        anchors = headings[page] = set()
        fence = None
        for number, line in enumerate(page.read_text(encoding="utf-8").splitlines(), 1):
            location = f"{page.relative_to(ROOT)}:{number}"
            if fence is not None:
                if line.strip() == "```":
                    if fence == "sh":
                        result = subprocess.run(
                            ["sh", "-n"], input=body, text=True, capture_output=True
                        )
                        if result.returncode:
                            errors.append(f"{start}: {result.stderr.strip()}")
                    fence = None
                else:
                    body += line + "\n"
                continue
            if line.lstrip().startswith("```"):
                fence = line.lstrip()[3:].strip()
                start = location
                body = ""
                continue
            title = re.match(r"^#{1,6} +(.+)", line)
            if title:
                slug = re.sub(r"[^\w -]", "", title[1].lower().strip()).replace(" ", "-")
                anchor = slug
                suffix = 0
                while anchor in anchors:
                    suffix += 1
                    anchor = f"{slug}-{suffix}"
                anchors.add(anchor)
            for link in re.findall(r"\]\(([^)\s]+)\)", line):
                url = urlsplit(link)
                if not url.scheme and not url.netloc:
                    target = (page.parent / unquote(url.path)).resolve() if url.path else page
                    links.append((location, link, target, unquote(url.fragment)))
        if fence is not None:
            errors.append(f"{start}: unclosed code fence")

    for location, link, target, anchor in links:
        if not target.is_relative_to(ROOT) or not target.exists():
            errors.append(f"{location}: missing local target {link}")
        elif anchor and anchor not in headings.get(target, set()):
            errors.append(f"{location}: missing heading {link}")

    if errors:
        raise SystemExit("\n".join(errors))
    print(f"Checked {len(pages)} Markdown files and {len(links)} local links")


if __name__ == "__main__":
    main()
