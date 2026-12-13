"""write the table of audit events cpython raises, read from its own source

a catchpoint names an audit event, and cpython has no registry of them: an event
is a string literal at the call that raises it. so a misspelled name is a
catchpoint nothing will ever raise, and the one thing bpd must not do is report
it set. `crates/bpd_core/src/catch/events.rs` is the table it is refused against,
and this is how that table is made rather than typed

    uv run --no-project --python 3.15 python scripts/audit_events.py \
        /path/to/cpython v3.13.0 v3.13.15 v3.14.0 v3.14.7 v3.15.0rc1 \
        > crates/bpd_core/src/catch/events.rs

it reads each tag through `git grep` and `git show`, so the checkout is not
touched. an event is raised from C through `PySys_Audit`, `PySys_AuditTuple` or
`_PySys_Audit`, and from python through `sys.audit` — every one of them with the
event as a string literal, which this checks rather than assumes: a call whose
event is not a literal is printed on stderr and fails the run, because a name
this cannot read is a name the table would silently not have

run with the newest release the tags reach, because it reads the standard
library with `ast`, and 3.15's has `lazy import` (PEP 810) in it

the tests and the test programs of cpython raise events of their own, and they
are not cpython's: `Lib/test`, `Programs/_testembed.c` and the `_testcapi`
modules are left out

an event is listed with the first minor release of the tags given that raises
it. none has been taken away between 3.13 and 3.15, and a run in which one was
fails rather than writing a table that cannot say so

## which platforms raise it

an event raised only on windows is one no catchpoint on macos or linux can
stop at, so each is listed with where it can be raised, read by one rule:

- a C call is raised on a platform when the build for that platform compiles
  its file — `Makefile.pre.in` and `Modules/Setup.*.in` for posix, the
  `PCbuild` projects for windows — and the preprocessor branch it is in can be
  taken there. a condition is evaluated three-valued: the windows macros
  (`MS_WINDOWS` and its kin) are known on both sides, everything else —
  `HAVE_FORK`, a version — is unknown, and unknown counts as reachable
- a python call is raised on a platform when its module can be imported there:
  a module whose unconditional imports reach a C module only one platform
  builds — `pty` reaches `termios` — is that platform's, and a call under an
  `if` that tests `sys.platform` or `os.name` is raised where the test can be
  true. a test this cannot read counts as reachable

an event's platforms are the union over its calls, and a run in which they
differ between releases fails, because the table holds one answer per event

unknown counting as reachable is the half the table cannot finish: a posix
build's branches are configure's. so it also lists every event some release
raises from python, and the agent reads the rest — raised from C alone — out
of the build's own binaries, where a call's event is a string literal
"""

from __future__ import annotations

import ast
import functools
import re
import subprocess
import sys

C_CALL = re.compile(
    r"(?:PySys_Audit(?:Tuple)?|_PySys_Audit)\(\s*(?:(?:tstate|ts|current_tstate)\s*,\s*)?"
    r"(\"([^\"]*)\"|[^\s,)]+)",
    re.S,
)
PY_CALL = re.compile(
    r"(?:_?sys\.audit|\baudit)\(\s*(?:[rf]?['\"]([^'\"]*)['\"]|([^\s,)]+))"
)

# the implementations of the auditing functions themselves, whose event is the
# parameter they were handed rather than a name
NOT_AN_EVENT = {"event", "const", "PyThreadState", "PyObject"}

LEFT_OUT = [
    ":!Lib/test/*",
    ":!Lib/idlelib/idle_test/*",
    ":!Programs/_testembed.c",
    ":!Modules/_testcapimodule.c",
    ":!Modules/_testcapi/*",
    ":!Modules/_testinternalcapi.c",
    ":!Modules/_testlimitedcapi/*",
]

# defined on every windows build and on none other. `MS_WINDOWS_APP` and the
# rest of its kin are the windows api partitions, each a windows build's
WINDOWS_MACROS = {
    "MS_WINDOWS",
    "MS_WIN32",
    "MS_WIN64",
    "_WIN32",
    "_WIN64",
    "_MSC_VER",
    "MS_WINDOWS_DESKTOP",
    "MS_WINDOWS_APP",
    "MS_WINDOWS_SYSTEM",
    "MS_WINDOWS_GAMES",
}

PLATFORMS = ("posix", "windows")


def git(repo: str, *arguments: str) -> str:
    done = subprocess.run(
        ["git", "-C", repo, *arguments], capture_output=True, text=True, check=False
    )
    if done.returncode not in (0, 1):
        sys.exit(f"git {' '.join(arguments)} failed: {done.stderr}")
    return done.stdout


@functools.cache
def show(repo: str, tag: str, path: str) -> str:
    return git(repo, "show", f"{tag}:{path}")


def sites(repo: str, tag: str, pattern: str, paths: list[str]) -> list[tuple[str, int]]:
    found = git(repo, "grep", "-n", "-E", pattern, tag, "--", *paths, *LEFT_OUT)
    calls = []
    for line in found.splitlines():
        _, path, number, _ = line.split(":", 3)
        calls.append((path, int(number)))
    return calls


def call_at(source: list[str], number: int) -> str:
    return "\n".join(source[number - 1 : number + 3])


# the preprocessor, three-valued: True, False or None for "cannot say"


def evaluate(condition: str, platform: str) -> bool | None:
    condition = re.sub(r"/\*.*?\*/|//.*", "", condition).strip()
    tokens = re.findall(r"defined|\w+|&&|\|\||!|\(|\)|[<>=!]=?|\S", condition)
    position = 0

    def peek() -> str | None:
        return tokens[position] if position < len(tokens) else None

    def take() -> str:
        nonlocal position
        position += 1
        return tokens[position - 1]

    def macro(name: str) -> bool | None:
        if name in WINDOWS_MACROS:
            return platform == "windows"
        return None

    def primary() -> bool | None:
        token = take()
        if token == "!":
            value = primary()
            return None if value is None else not value
        if token == "(":
            value = either()
            if peek() == ")":
                take()
            return value
        if token == "defined":
            parenthesised = peek() == "("
            if parenthesised:
                take()
            name = take()
            if parenthesised and peek() == ")":
                take()
            return macro(name)
        if token.isdigit():
            return token != "0"
        value = macro(token)
        # a comparison of anything is something this cannot say
        while peek() is not None and peek() not in ("&&", "||", ")"):
            take()
            value = None
        return value

    def both() -> bool | None:
        value = primary()
        while peek() == "&&":
            take()
            right = primary()
            if value is False or right is False:
                value = False
            elif value is None or right is None:
                value = None
        return value

    def either() -> bool | None:
        value = both()
        while peek() == "||":
            take()
            right = both()
            if value is True or right is True:
                value = True
            elif value is None or right is None:
                value = None
        return value

    return either()


def negate(value: bool | None) -> bool | None:
    return None if value is None else not value


def conjunction(values: list[bool | None]) -> bool | None:
    if False in values:
        return False
    if None in values:
        return None
    return True


def reachable_lines(source: list[str], platform: str) -> list[bool | None]:
    """whether each line is compiled on a platform, three-valued"""
    # each open `#if` is the branches seen so far and whether this one is taken
    stack: list[tuple[list[bool | None], bool | None]] = []
    reached: list[bool | None] = []
    for text in source:
        directive = re.match(r"\s*#\s*(if|ifdef|ifndef|elif|else|endif)\b(.*)", text)
        if directive:
            kind, rest = directive.group(1), directive.group(2).strip()
            if kind == "if":
                taken = evaluate(rest, platform)
                stack.append(([taken], taken))
            elif kind == "ifdef":
                taken = evaluate(f"defined({rest.split()[0]})", platform)
                stack.append(([taken], taken))
            elif kind == "ifndef":
                taken = negate(evaluate(f"defined({rest.split()[0]})", platform))
                stack.append(([taken], taken))
            elif kind in ("elif", "else") and stack:
                earlier, _ = stack[-1]
                none_before = conjunction([negate(value) for value in earlier])
                this = True if kind == "else" else evaluate(rest, platform)
                taken = conjunction([none_before, this])
                stack[-1] = ([*earlier, this], taken)
            elif kind == "endif" and stack:
                stack.pop()
        reached.append(conjunction([taken for _, taken in stack]))
    return reached


def built(repo: str, tag: str) -> dict[str, set[str]]:
    """the source files, without their extension, each platform's build compiles"""
    posix: set[str] = set()
    for stem in re.findall(r"([\w./-]+)\.o\b", show(repo, tag, "Makefile.pre.in")):
        posix.add(stem.removeprefix("$(srcdir)/"))
    for setup in ("Modules/Setup.bootstrap.in", "Modules/Setup.stdlib.in"):
        for stem in re.findall(r"([\w/]+)\.c\b", show(repo, tag, setup)):
            posix.add(f"Modules/{stem}")
    windows: set[str] = set()
    for project in git(repo, "ls-tree", "--name-only", tag, "PCbuild/").split():
        if project.endswith(".vcxproj"):
            for path in re.findall(
                r'ClCompile Include="\.\.\\([^"]+)\.c(?:pp)?"', show(repo, tag, project)
            ):
                windows.add(path.replace("\\", "/"))
    return {"posix": posix, "windows": windows}


def c_modules(repo: str, tag: str) -> dict[str, set[str]]:
    """the C extension modules each platform builds, by import name"""
    posix: set[str] = set()
    for setup in ("Modules/Setup.bootstrap.in", "Modules/Setup.stdlib.in"):
        for line in show(repo, tag, setup).splitlines():
            line = re.sub(r"@\w+@", "", line).strip()
            if line and not line.startswith("#") and re.match(r"\w+\s+\S+\.c", line):
                posix.add(line.split()[0])
    # the core's own modules, which each build registers in its own table
    posix |= set(re.findall(r"PyInit_(\w+)", show(repo, tag, "Modules/config.c.in")))
    windows = set(re.findall(r"PyInit_(\w+)\(void\)", show(repo, tag, "PC/config.c")))
    for listed in re.findall(
        r'<(?:Extension|External)Modules Include="([^"@]+)"',
        show(repo, tag, "PCbuild/pcbuild.proj"),
    ):
        windows |= set(listed.split(";"))
    return {"posix": posix, "windows": windows}


@functools.cache
def lib_path(repo: str, tag: str, module: str) -> str | None:
    stem = module.replace(".", "/")
    for candidate in (f"Lib/{stem}.py", f"Lib/{stem}/__init__.py"):
        if git(repo, "ls-tree", "--name-only", tag, "--", candidate).strip():
            return candidate
    return None


def unconditional_imports(tree: ast.Module) -> list[str]:
    """the modules a module imports at its top level, outside any `try` or `if`

    a lazy import (PEP 810) is not one: it imports nothing until the name is
    used
    """
    imported = []
    for statement in tree.body:
        if getattr(statement, "is_lazy", False):
            continue
        if isinstance(statement, ast.Import):
            imported.extend(alias.name for alias in statement.names)
        elif (
            isinstance(statement, ast.ImportFrom)
            and statement.level == 0
            and statement.module
        ):
            imported.append(statement.module)
    return imported


def importable(
    repo: str, tag: str, module: str, modules: dict[str, set[str]], seen: set[str]
) -> set[str]:
    """the platforms a stdlib module can be imported on"""
    if module in seen:
        return set(PLATFORMS)
    seen.add(module)
    top = module.split(".")[0]
    in_c = {platform for platform in PLATFORMS if top in modules[platform]}
    if in_c and in_c != set(PLATFORMS):
        return in_c
    path = lib_path(repo, tag, module)
    if path is None:
        return set(PLATFORMS)
    platforms = set(PLATFORMS)
    for imported in unconditional_imports(ast.parse(show(repo, tag, path))):
        platforms &= importable(repo, tag, imported, modules, seen)
    return platforms


def module_of(path: str) -> str:
    return (
        path.removeprefix("Lib/")
        .removesuffix(".py")
        .removesuffix("/__init__")
        .replace("/", ".")
    )


def platform_test(
    test: ast.expr, names: dict[str, ast.expr], platform: str
) -> bool | None:
    """what a python `if` test that asks about the platform says, three-valued

    `sys.platform` and `os.name` compared with a literal, `.startswith` of
    one, a module-level name bound to one of those — `subprocess`'s
    `_mswindows` — and `not`, `and` and `or` of them. anything else is
    something this cannot say
    """
    windows = platform == "windows"
    if isinstance(test, ast.Name) and test.id in names:
        return platform_test(names[test.id], names, platform)
    if isinstance(test, ast.UnaryOp) and isinstance(test.op, ast.Not):
        return negate(platform_test(test.operand, names, platform))
    if isinstance(test, ast.BoolOp):
        values = [platform_test(value, names, platform) for value in test.values]
        if isinstance(test.op, ast.And):
            return conjunction(values)
        if True in values:
            return True
        return None if None in values else False
    asked = ast.unparse(test)
    match = re.fullmatch(
        r"(?:_?sys\.platform|os\.name|name)\s*(==|!=)\s*['\"](\w+)['\"]", asked
    )
    if match:
        is_windows = match.group(2) in ("win32", "nt")
        if is_windows:
            equal = windows
        elif windows:
            equal = False
        else:
            # `darwin`, `linux`: which posix it is is not this table's question
            equal = None
        return equal if match.group(1) == "==" else negate(equal)
    match = re.fullmatch(r"_?sys\.platform\.startswith\(['\"](\w+)['\"]\)", asked)
    if match:
        if match.group(1) == "win":
            return windows
        return False if windows else None
    return None


def reached_in_python(tree: ast.Module, number: int, platform: str) -> bool | None:
    """whether a line of a module runs on a platform, by the `if`s around it"""
    names = {
        target.id: statement.value
        for statement in tree.body
        if isinstance(statement, ast.Assign)
        for target in statement.targets
        if isinstance(target, ast.Name)
    }
    taken: list[bool | None] = []
    for node in ast.walk(tree):
        if not isinstance(node, ast.If) or not node.lineno < number <= (
            node.end_lineno or 0
        ):
            continue
        said = platform_test(node.test, names, platform)
        in_body = any(
            child.lineno <= number <= (child.end_lineno or child.lineno)
            for child in node.body
        )
        taken.append(said if in_body else negate(said))
    return conjunction(taken)


def raised_at(repo: str, tag: str) -> dict[str, set[str]]:
    """every event of a release, with the platforms that can raise it"""
    platforms: dict[str, set[str]] = {}
    unread: list[str] = []
    files = built(repo, tag)
    modules = c_modules(repo, tag)

    sources: dict[str, list[str]] = {}
    reached: dict[tuple[str, str], list[bool | None]] = {}
    for path, number in sites(
        repo, tag, r"(PySys_Audit(Tuple)?|_PySys_Audit)\(", ["*.c", "*.h"]
    ):
        source = sources.setdefault(path, show(repo, tag, path).splitlines())
        for match in C_CALL.finditer(call_at(source, number)):
            if match.group(2) is None:
                if match.group(1) not in NOT_AN_EVENT:
                    unread.append(f"{path}:{number}: {match.group(0)}")
                continue
            stem = path.rsplit(".", 1)[0]
            where = platforms.setdefault(match.group(2), set())
            for platform in PLATFORMS:
                compiled = path.endswith(".h") or stem in files[platform]
                if not compiled and not any(
                    stem in files[other] for other in PLATFORMS
                ):
                    sys.exit(
                        f"{tag}: neither build compiles `{path}`, so where it raises is unknown"
                    )
                line = reached.setdefault(
                    (path, platform), reachable_lines(source, platform)
                )
                if compiled and line[number - 1] is not False:
                    where.add(platform)
            break

    python_sites: dict[str, list[tuple[str, int]]] = {}
    for path, number in sites(
        repo, tag, r"(sys\.audit|_sys\.audit|\baudit)\(", ["Lib/*.py"]
    ):
        source = sources.setdefault(path, show(repo, tag, path).splitlines())
        for match in PY_CALL.finditer(call_at(source, number)):
            if match.group(1) is None:
                unread.append(f"{path}:{number}: {match.group(0)}")
                continue
            python_sites.setdefault(match.group(1), []).append((path, number))
            break
    for name, calls in python_sites.items():
        where = platforms.setdefault(name, set())
        for path, number in calls:
            tree = ast.parse("\n".join(sources[path]))
            for platform in importable(repo, tag, module_of(path), modules, set()):
                if reached_in_python(tree, number, platform) is not False:
                    where.add(platform)

    if unread:
        sys.exit(f"{tag} raises events this cannot read as names: {unread}")
    return platforms, set(python_sites)


def minor_of(tag: str) -> int:
    version = re.match(r"v3\.(\d+)\.", tag)
    if version is None:
        sys.exit(f"`{tag}` is not a cpython release tag")
    return int(version.group(1))


def raised(where: set[str]) -> str:
    if where == set(PLATFORMS):
        return "Raised::Everywhere"
    if where == {"windows"}:
        return "Raised::OnWindows"
    if where == {"posix"}:
        return "Raised::OffWindows"
    sys.exit("an event no platform raises is not an event")


def main() -> None:
    repo, *tags = sys.argv[1:]
    since: dict[str, int] = {}
    held_by: dict[int, set[str]] = {}
    where: dict[str, set[str]] = {}
    from_python: set[str] = set()
    for tag in tags:
        events, in_python = raised_at(repo, tag)
        from_python |= in_python
        minor = minor_of(tag)
        held_by.setdefault(minor, set()).update(events)
        for name, platforms in events.items():
            since[name] = min(since.get(name, minor), minor)
            if name in where and where[name] != platforms:
                sys.exit(
                    f"`{name}` is raised on {sorted(where[name])} at one release and "
                    f"{sorted(platforms)} at {tag}, and the table holds one answer"
                )
            where[name] = platforms
    minors = sorted(held_by)
    for earlier, later in zip(minors, minors[1:], strict=False):
        gone = held_by[earlier] - held_by[later]
        if gone:
            sys.exit(
                f"3.{later} no longer raises {sorted(gone)}, and the table cannot say so"
            )

    print("// generated by `scripts/audit_events.py` — do not edit by hand")
    print(f"// read from cpython at {', '.join(tags)}")
    print()
    print("use super::Raised;")
    print()
    print("/// the newest minor release the table was read from")
    print(f"pub const READ_THROUGH: u8 = {minors[-1]};")
    print()
    print("/// the oldest minor release the table was read from")
    print(f"pub const READ_FROM: u8 = {minors[0]};")
    print()
    print("/// every event, with the first minor release that raises it and where")
    print("pub(super) const EVENTS: &[(&str, u8, Raised)] = &[")
    for name in sorted(since):
        print(f'    ("{name}", {since[name]}, {raised(where[name])}),')
    print("];")
    print()
    print("/// every event some release raises from python, through `sys.audit`, as")
    print("/// well as or instead of from C")
    print("pub(super) const FROM_PYTHON: &[&str] = &[")
    for name in sorted(from_python):
        print(f'    "{name}",')
    print("];")


if __name__ == "__main__":
    main()
