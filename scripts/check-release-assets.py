#!/usr/bin/env python3
"""Every release asset the site links to must be one the release really builds.

The site's Kubernetes quickstart said:

    kubectl apply -f https://github.com/.../releases/latest/download/operator.yaml

and nothing in the release workflow ever produced `operator.yaml`, so that
command answered 404 for every release that was ever published. Nobody
noticed because the link-checker checks pages, and a release asset is not a
page.

This reads the asset names out of the site and checks each one against what
the publish job uploads. It is deliberately narrow: it does not fetch
anything, so it works offline and on a fork, and it fails the build rather
than warning, because a quickstart is the first thing a stranger runs.
"""

import html
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SITE = ROOT / "site" / "index.html"
RELEASE = ROOT / ".github" / "workflows" / "release.yml"

# Assets the quick start must link by name. Keeping this list short and
# explicit is the point: it is what stops the check passing vacuously.
REQUIRED = ("operator.yaml", "wagoncluster-minimal.yaml")


def version() -> str:
    text = (ROOT / "Cargo.toml").read_text()
    m = re.search(r"^\[workspace\.package\].*?^version = \"([^\"]+)\"",
                  text, re.M | re.S)
    if not m:
        sys.exit("could not read the workspace version from Cargo.toml")
    return m.group(1)


def linked_assets() -> set[str]:
    """Asset names the site tells people to download.

    The site wraps long URLs with a trailing backslash and a newline so they
    stay readable in the <pre>; undo that before matching, or the name comes
    back split in half.
    """
    raw = SITE.read_text()
    joined = re.sub(r"\\\s*\n\s*", "", raw)
    return set(re.findall(r"releases/latest/download/([A-Za-z0-9._-]+)", joined))


def built_assets(v: str) -> set[str]:
    """What the publish job uploads.

    `files: dist/*` means anything written into dist/, so the check is: for
    each asset the site names, is there a step that writes that name into
    dist/ -- or, for the per-platform tarballs, a build matrix that produces
    it. The tarball names carry the version and the target triple, so they
    are matched by shape rather than listed.
    """
    text = RELEASE.read_text()
    built = set()
    for name in re.findall(r"dist/([A-Za-z0-9._-]+)", text):
        built.add(name)
    if "SHA256SUMS" in text:
        built.add("SHA256SUMS")
    return built


def broken_steps() -> list[str]:
    """Lines of the quick start that fail right after a download that worked.

    The rename turned `cd kausd` into `cd wagond`, but the clone makes a
    directory named after the repository. And the binaries are packed inside
    `wagon-<version>-<target>/`, so `./wagond` finds nothing.
    """
    page = html.unescape(SITE.read_text())
    wrong = []
    for repo, into in re.findall(
            r"git clone https://github\.com/[\w-]+/([\w-]+)\s+cd ([\w-]+)", page):
        if repo != into:
            wrong.append(f"cd {into}: the clone makes {repo}/")
    if re.search(r"tar xz\s+\./wagond\b", page):
        wrong.append("./wagond: the archive unpacks into wagon-<version>-<target>/")
    return wrong


def main() -> int:
    v = version()
    linked = linked_assets()
    built = built_assets(v)
    # A floor. This check can only see URLs it can read, so rewriting the
    # quick start to build them from a shell variable made it pass while
    # verifying nothing -- which happened once, while fixing #49, and went
    # unnoticed because the exit code stayed 0. A guard that goes quiet when
    # the page changes shape is worse than no guard, because it is trusted.
    for required in REQUIRED:
        if required not in linked:
            print(f"  MISSING FROM THE SITE  {required}")
            print()
            print(f"The quick start no longer links {required} as a plain URL.")
            print("Either it was dropped, or the URL is now assembled at runtime")
            print("(a shell variable, string concatenation) where this check cannot")
            print("read it. Write the URL out in full: a visitor copying one line at")
            print("a time needs it whole anyway.")
            return 1

    if not linked:
        print("the site links no release assets; nothing to check")
        return 0

    # The per-platform tarballs come out of the build matrix, not a named
    # step, so accept anything shaped like one for the version being built.
    tarball = re.compile(rf"^wagon-{re.escape(v)}-[a-z0-9_]+-[a-z0-9-]+\.tar\.gz$")

    missing = []
    for name in sorted(linked):
        if name in built or tarball.match(name):
            print(f"  ok       {name}")
        else:
            missing.append(name)
            print(f"  MISSING  {name}")

    if missing:
        print()
        print("The site tells people to download these, and the release does "
              "not publish them:")
        for name in missing:
            print(f"  https://github.com/wagonse/wagon/releases/latest/"
                  f"download/{name}")
        print()
        print("Either build the asset in .github/workflows/release.yml, or "
              "stop linking it from site/index.html.")
        return 1

    wrong = broken_steps()
    if wrong:
        print("\nThe quick start fails after its download:")
        for line in wrong:
            print(f"  {line}")
        return 1

    print(f"\nevery asset the site links is built by the release ({v})")
    return 0


if __name__ == "__main__":
    sys.exit(main())
