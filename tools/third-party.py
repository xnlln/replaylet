"""Writes THIRD-PARTY-LICENSES.txt: the licence texts of every library that
ends up in the exe. Run it again after changing Cargo.lock:

    python tools/third-party.py
"""
import json
import subprocess
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
NAMES = ("LICENSE", "LICENCE", "COPYING", "NOTICE", "UNLICENSE", "OFL", "UFL")

meta = json.loads(subprocess.run(
    ["cargo", "metadata", "--locked", "--format-version", "1",
     "--filter-platform", "x86_64-pc-windows-gnu"],
    cwd=ROOT, check=True, capture_output=True).stdout)

nodes = {n["id"]: n for n in meta["resolve"]["nodes"]}
packages = {p["id"]: p for p in meta["packages"]}

# Follow normal dependencies only: build tools and tests are not in the exe.
root = meta["resolve"]["root"]
seen, todo = {root}, [root]
while todo:
    for dep in nodes[todo.pop()]["deps"]:
        if any(k["kind"] is None for k in dep["dep_kinds"]) and dep["pkg"] not in seen:
            seen.add(dep["pkg"])
            todo.append(dep["pkg"])
seen.discard(root)

texts, listing, bare = {}, [], []
for p in sorted((packages[i] for i in seen), key=lambda p: (p["name"], p["version"])):
    label = f"{p['name']} {p['version']}"
    listing.append(f"{label}  ({p['license']})  {p['repository'] or ''}".rstrip())
    folder = Path(p["manifest_path"]).parent
    files = [f for f in sorted(folder.rglob("*"))
             if f.is_file() and f.suffix.lower() in ("", ".txt", ".md")
             and (f.name.upper().startswith(NAMES) or f.parent.name == "fonts")]
    if not files:
        bare.append(f"{label}  by {', '.join(p['authors']) or 'its contributors'}")
    for f in files:
        text = f.read_text(encoding="utf-8", errors="replace").replace("\r\n", "\n").strip()
        texts.setdefault(text, []).append(label)

rule = "=" * 78
out = ["This program includes the open source libraries below.", "", *listing, ""]
if bare:
    out += ["These come without a licence file of their own. They are used under the",
            "Apache License 2.0, whose text is included below:", "", *bare, ""]
for text, users in texts.items():
    out += [rule, "Used by: " + ", ".join(dict.fromkeys(users)), rule, "", text, ""]
(ROOT / "THIRD-PARTY-LICENSES.txt").write_text("\n".join(out), encoding="utf-8", newline="\n")
print(f"{len(listing)} libraries, {len(texts)} licence texts")
