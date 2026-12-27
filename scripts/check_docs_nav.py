"""check the docs tree against the zensical.toml nav

two lists are meant to agree: the pages on disk under `docs/user`, which is what
the site is built from, and the document paths in the `zensical.toml` nav. a page missing from the nav is orphaned in the
built site, and a nav entry with no page behind it is a dead link

`zensical build --strict` reports neither, so this is the only guard against the
two drifting apart

the design docs in `docs/development` are not in the site, so nothing builds them:
their links to each other are checked here instead
"""

from __future__ import annotations

import re
import sys
import tomllib
from pathlib import Path

ROOT = Path(__file__).parent.parent
DOCS = ROOT / "docs"
USER = DOCS / "user"
DESIGN = DOCS / "development"


def nav_paths(nav: object) -> list[str]:
    """every document path in the nav, in nav order"""
    if isinstance(nav, str):
        return [nav]
    if isinstance(nav, list):
        return [path for entry in nav for path in nav_paths(entry)]
    if isinstance(nav, dict):
        return [path for value in nav.values() for path in nav_paths(value)]
    return []


# a test in this project is named as a sentence — `a_...`, `the_...`,
# `every_...` — so a backticked name of that shape in the docs is a claim that
# such a thing exists in the tree. three times in one session a page went on
# naming something after the code moved, which is the failure this catches
SENTENCE = re.compile(r"^(a|an|the|every|nothing|no|what|which|only|both)_[a-z0-9_]+$")


def _snake(name: str) -> str:
    """the serde `snake_case` spelling of a variant, which docs quote as a value"""
    return re.sub(r"(?<!^)(?=[A-Z])", "_", name).lower()


def _known_names() -> set[str]:
    """every function and variant the crates define, in the spelling docs use"""
    source = "\n".join(
        path.read_text(encoding="utf-8") for path in (ROOT / "crates").rglob("*.rs")
    )
    names = set(re.findall(r"\bfn ([a-z_][a-z0-9_]*)", source))
    names |= {
        _snake(variant)
        for variant in re.findall(r"^\s{4}([A-Z][A-Za-z0-9]+)\s*[{,(]", source, re.M)
    }
    return names


def vanished_names() -> list[str]:
    """sentence-shaped names the docs cite that no longer exist in the crates"""
    known = _known_names()
    pages = list(DOCS.rglob("*.md")) + [
        ROOT / "README.md",
        ROOT / "CONTRIBUTING.md",
        ROOT / "ROADMAP.md",
    ]
    gone: dict[str, set[str]] = {}
    for page in pages:
        if not page.is_file():
            continue
        for found in re.finditer(
            r"`([a-z][a-z0-9_]{15,})`", page.read_text(encoding="utf-8")
        ):
            name = found.group(1)
            if SENTENCE.match(name) and name not in known:
                gone.setdefault(name, set()).add(str(page.relative_to(ROOT)))
    return [
        f"{name} — cited by {', '.join(sorted(where))}"
        for name, where in sorted(gone.items())
    ]


def _links(page: Path) -> list[tuple[int, str]]:
    """every relative link of a page, with the line it is on"""
    return [
        (number, target)
        for number, line in enumerate(
            page.read_text(encoding="utf-8").splitlines(), start=1
        )
        for target in re.findall(r"\]\(([^)]+)\)", line)
        if not target.startswith(("http://", "https://", "mailto:"))
    ]


def escaping_links() -> list[str]:
    """every relative link of a page in the site that leaves `docs/user`

    the site is built from this directory, so `../../ROADMAP.md` resolves to nothing
    and `zensical build --strict` fails on it. that has been written three separate
    times, always by someone reaching for the roadmap, and each time it was found by
    a CI job rather than by the hooks — so it is checked here, where it costs nothing
    """
    return [
        f"{page.relative_to(DOCS)}:{number} -> {target}"
        for page in sorted(USER.rglob("*.md"))
        for number, target in _links(page)
        if not (page.parent / target.split("#", 1)[0])
        .resolve()
        .is_relative_to(USER.resolve())
    ]


def _anchors(page: Path) -> set[str]:
    """the anchor github gives each heading of a page"""
    anchors: set[str] = set()
    fenced = False
    for line in page.read_text(encoding="utf-8").splitlines():
        if line.lstrip().startswith("```"):
            fenced = not fenced
        heading = None if fenced else re.match(r"#{1,6} +(.+?) *$", line)
        if heading is None:
            continue
        said = re.sub(r"\[([^]]*)\]\([^)]*\)", r"\1", heading.group(1)).lower()
        base = re.sub(r"[^\w\- ]", "", said).replace(" ", "-")
        anchor, count = base, 0
        while anchor in anchors:
            count += 1
            anchor = f"{base}-{count}"
        anchors.add(anchor)
    return anchors


def broken_design_links() -> list[str]:
    """every relative link of a design page whose page or heading is not there"""
    broken = []
    for page in sorted(DESIGN.rglob("*.md")):
        for number, target in _links(page):
            path, _, anchor = target.partition("#")
            landing = (page.parent / path).resolve() if path else page
            if not landing.is_file() or (anchor and anchor not in _anchors(landing)):
                broken.append(f"{page.relative_to(DOCS)}:{number} -> {target}")
    return broken


def main() -> int:
    config = tomllib.loads((ROOT / "zensical.toml").read_text())
    nav = nav_paths(config["project"]["nav"])

    on_disk = sorted(p.relative_to(USER).as_posix() for p in USER.rglob("*.md"))

    problems: list[str] = []

    def report(label: str, items: list[str]) -> None:
        if items:
            problems.append(f"{label}:\n" + "\n".join(f"  - {i}" for i in items))

    report("on disk but not in the zensical.toml nav", sorted(set(on_disk) - set(nav)))
    report(
        "in the zensical.toml nav but missing on disk",
        sorted(p for p in nav if not (USER / p).is_file()),
    )
    report(
        "duplicated in the zensical.toml nav",
        sorted({p for p in nav if nav.count(p) > 1}),
    )
    report(
        "linking out of docs/user, which the site cannot resolve — quote the file "
        "or say its name instead of linking to it",
        escaping_links(),
    )
    report(
        "a link in the design docs to a page or a heading that is not there",
        broken_design_links(),
    )
    report(
        "named as evidence in the docs and gone from the crates — a page that "
        "cites a test by a name nothing has is a page nobody can check",
        vanished_names(),
    )

    if problems:
        print("\n\n".join(problems), file=sys.stderr)
        print(
            f"\n{len(problems)} problem(s) — see {Path(__file__).name}", file=sys.stderr
        )
        return 1

    print(f"{len(on_disk)} pages: the nav and the disk agree")
    return 0


if __name__ == "__main__":
    sys.exit(main())
