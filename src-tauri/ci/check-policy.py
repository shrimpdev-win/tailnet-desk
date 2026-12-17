"""Check browser assets, secrets in Rust logging, and pinned license inputs."""
import json
import re
import sys
import tomllib
from pathlib import Path


def violations(path, text, checks):
    for name, regex in checks.items():
        for match in re.finditer(regex, text, re.I | re.S):
            yield f"{path}:{text.count(chr(10), 0, match.start()) + 1} {name}"


HTML = {
    "inline style": r"<style\b|\sstyle\s*=",
    "inline handler": r"\son[a-z]+\s*=|javascript\s*:",
    "inline script": r"<script\b(?![^>]*\ssrc\s*=)|<script\b[^>]*>\s*(?!\s|</script\s*>)",
}
BROWSER = {
    "HTML mutation": r"\b(?:innerHTML|outerHTML|insertAdjacentHTML)\b|document\.write\s*\(",
    "dynamic code": r"\beval\s*\(|\bnew\s+Function\b",
    "style injection": r"""setAttribute\s*\(\s*['"]style['"]|\.cssText\s*=""",
}
RUST = {
    "potential secret in log": (
        r"\b(?:trace|debug|info|warn|error|dbg|e?print(?:ln)?)!\s*\("
        r"(?:(?!\)\s*;).)*?\b(?:pin|pin_or_token|key_der|session_id|credential|secret|"
        r"resume_token|resume_ticket|proof|digest|token|window_title|clipboard_text|clipboard_png|png_bytes|"
        r"msg|request|req|dto|identity)\b"
    )
}


def browser_fixtures():
    tests = [
        "<style>p{}</style>", '<div style="display:none">', "<script>run()</script>",
        "a.innerHTML", "a.outerHTML", "a.insertAdjacentHTML(", "eval(x)", "new Function(x)",
    ]
    for i, text in enumerate(tests):
        if not list(violations("fixture", text, BROWSER | HTML)):
            yield f"Browser rule missed fixture {i}"
    yield from violations("external script", '<script src="app.js" defer></script>', BROWSER | HTML)
    if not list(violations("fixture", 'tracing::warn!("bad {}", req.pin);', RUST)):
        yield "Rust PIN logging rule did not fire"
    for field in ("resume_token", "resume_ticket", "proof", "digest", "token", "window_title",
                  "clipboard_text", "clipboard_png", "png_bytes"):
        if not list(violations("fixture", f'tracing::debug!("value {{:?}}", data.{field});', RUST)):
            yield f"Rust logging rule missed {field}"


def check(fixtures_only=False):
    root = Path(__file__).resolve().parents[2]
    yield from browser_fixtures()
    for path in (() if fixtures_only else (root / "ui").rglob("*")):
        if path.suffix.lower() in {".html", ".js", ".mjs"}:
            rules = BROWSER | HTML if path.suffix.lower() == ".html" else BROWSER
            yield from violations(path, path.read_text(encoding="utf-8"), rules)
    for src in [root / "src-tauri/src", *(root / "crates").glob("*/src")]:
        for path in src.rglob("*.rs"):
            yield from violations(path, path.read_text(encoding="utf-8"), RUST)
    reviewed = json.loads((root / "src-tauri/ci/package-lock.json").read_text())
    if reviewed != json.loads((root / "package-lock.json").read_text()):
        yield "The installed and reviewed npm dependency locks differ"
    lock = reviewed["packages"]
    if lock[""]["devDependencies"] != json.loads((root / "package.json").read_text())["devDependencies"]:
        yield "Update the CI npm lock"
    for name, pkg in lock.items():
        if name and (pkg.get("license") not in {"MIT", "Apache-2.0", "Apache-2.0 OR MIT", "MIT OR Apache-2.0"}
                     or not pkg.get("integrity", "").startswith("sha512-")):
            yield f"Review npm license/integrity for {name}"
    notices = (root / "THIRD_PARTY_NOTICES.md").read_text(encoding="utf-8")
    for pkg in tomllib.loads((root / "Cargo.lock").read_text())["package"]:
        if pkg["name"] == "ring" and "ring " + pkg["version"] not in notices:
            yield "Review the new ring license and update notices"


if __name__ == "__main__":
    errors = list(check(fixtures_only=sys.argv[1:] == ["--browser-fixtures-only"]))
    if errors:
        sys.exit("\n".join(errors))
