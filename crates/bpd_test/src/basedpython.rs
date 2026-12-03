//! a basedpython build directory, written rather than transpiled
//!
//! basedpython transpiles `.by` to `.py` and the interpreter runs the `.py`, so
//! every test about a `.by` location needs three files that agree: the source, the
//! generated python, and the `_by_sourcemap.py` between them whose digests are
//! true of both.
//!
//! ## why the pairs are written rather than transpiled
//!
//! a source map is a claim about two files and a line table between them, and the
//! digests are what make the claim checkable. nothing about `bpd` reading one
//! depends on the transpiler having produced it — the same file written by hand
//! with true digests **is** a valid map, and the format it has to be in is pinned
//! separately against output captured from `by run` itself, in
//! `bpd_core::source_map`.
//!
//! what writing them buys is the line table. the cases that decide whether the
//! source mapping rule holds — a generated line the transpiler invented, a `.by`
//! line nothing was generated for, a `.by` edited since the build — are each one
//! entry in that table, and reaching them through a real `by` would mean finding a
//! basedpython program that happens to produce each one and then depending on it
//! going on producing it. the tests depend on the *rule* instead.
//!
//! it also means they run wherever `cargo test` runs. the `by` binary is a sibling
//! repository rather than a package this suite installs, and a test that is
//! skipped when it is missing is a test that reports success while proving
//! nothing.
//!
//! ## the runner is captured rather than written
//!
//! what the interpreter runs is not the generated python as python's loader would
//! compile it. `by run` starts [`RUNNER`], its `_by_runner.py`, and that compiles
//! each staged module **as its `.by`** — named after the `.by` path, every line the
//! `.by` line it came from — so the locations a debugger reads out of a build are
//! the runner's doing. a runner written here would be a claim about that
//! construction; the one `by run` writes is the construction. it is kept byte for
//! byte as `by run` wrote it, and a `by` that changes it is a `by` whose builds
//! this suite no longer describes until it is captured again.
//!
//! ## it is here rather than beside one test
//!
//! two suites ask about `.by` locations from the two ends: `bpd_engine` asks the
//! engine directly, and `bpd`'s DAP acceptance drives the adapter as a process
//! over the wire. a build they each wrote for themselves would be two fixtures
//! that could disagree about what `by run` leaves on disk, which is the one thing
//! neither of them is testing.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use bpd_core::source_map::{MAP_FILENAME, PROJECT_FILENAME, Retranspiled, RetranspiledDigests};

/// the end of a map that names no runner and none of `by`'s own python, as `by`
/// writes one for a tree it starts no runner in. [`Build::name_bys_own`] puts
/// the names in its place
const NAMES_NONE_OF_ITS_OWN: &str = "LAUNCHER = None\n\nBY_CODE = []\n";

/// `_by_runner.py`, as `by run` writes it into every build it starts
///
/// captured from `by` `af5c2ced`, where it is `BY_RUNNER_SRC` in
/// `crates/ty/src/by_commands.rs`, byte for byte as a `by run` wrote it, with
/// the lines `by run` fills in filled. it imports the map's tables and
/// `_by_project` from the tree, which [`Build`] writes, and unpacks a module's
/// line table and columns the first time it locates that module. one runner
/// serves both ways `by run` runs a program: `_by_project.py`'s `IN_PLACE`
/// tells it which
pub const RUNNER: &str = include_str!("by_runner.py");

/// `_by_runner.py` as `by` writes it into the run directory of a program it
/// runs in place, which is every program a `by` from `d44d1a86` on runs
///
/// captured from `by` 0.0.4 (`6a45e8b3`) byte for byte as a `by run` wrote it, with the
/// lines `by run` fills in filled. it has no staged mode: [`RUNNER`] is the
/// runner of the last `by` that staged a program, which [`Build`] runs. it
/// holds its run directory through [`BOOT`] before it reads anything out of it
pub const RUNNER_IN_PLACE: &str = include_str!("by_runner_in_place.py");

/// `boot/_by_boot.py` of a run directory, as `by` 0.0.4 writes it
///
/// what every python of a program run in place takes the run directory's lock
/// through, the runner among them, and what a python the program starts gets
/// its import support from. `_MIN_VERSION`, which `by run` fills in with the
/// python the run's modules were transpiled for, is filled in for 3.13, the
/// oldest python bpd debugs
pub const BOOT: &str = include_str!("by_boot.py");

/// `boot/sitecustomize.py` of a run directory, as `by` 0.0.4 writes it
pub const BOOT_SITECUSTOMIZE: &str = include_str!("by_sitecustomize.py");

/// a line table as `by` packs it into the map: each generated line's
/// zero-based `.by` line, or `-` for one no `.by` line is behind, joined by
/// `,`, as a string literal
fn packed_line_table(lines: &[Option<u32>]) -> String {
    let numbers: Vec<String> = lines
        .iter()
        .map(|line| line.map_or_else(|| "-".to_owned(), |line| line.to_string()))
        .collect();
    format!("\"{}\"", numbers.join(","))
}

/// an entry of `COLUMNS` as `by` packs it: each generated line's runs joined by
/// `,` and ended by `;`, a run `start end by_line by_column`, or `start end`
/// for a qualifier, as a string literal
fn packed_columns(runs: &[Vec<ColumnRun>]) -> String {
    let mut packed = String::from("\"");
    for line in runs {
        let runs: Vec<String> = line
            .iter()
            .map(|(start, end, from)| match from {
                Some((line, column)) => format!("{start} {end} {line} {column}"),
                None => format!("{start} {end}"),
            })
            .collect();
        packed.push_str(&runs.join(","));
        packed.push(';');
    }
    packed.push('"');
    packed
}

/// one run of a generated line's columns: start, end, and the zero-based `.by`
/// line and column its text was copied from — `None` for a qualifier
pub type ColumnRun = (u32, u32, Option<(u32, u32)>);

/// the `.by` a person wrote
///
/// what is in it barely matters — the interpreter never reads it — but it is
/// real basedpython, and `line_of` is what names a line of it rather than a
/// number that goes stale
pub const SOURCE: &str = "\
def add(a: int, b: int) -> int:
    total = a + b
    return total


# a comment, which the transpile does not keep
def main() -> None:
    answer = add(2, 3)
    print(answer)


main()  # entry
";

/// the python `by` would have transpiled [`SOURCE`] to
///
/// the six line prelude is the point of it, and so is the comment that is not
/// here: the offset between the two files is not a constant, and a debugger that
/// assumed one would be reporting the wrong line of the wrong file with total
/// confidence
///
/// it writes its answer to `sys.argv[1]` rather than printing it, so that a test
/// can prove the program ran past a stop from outside the protocol — see
/// [`Build::marks`]
pub const GENERATED: &str = "\
from __future__ import annotations
import os
from pathlib import Path
import sys


def add(a: int, b: int) -> int:
    total = a + b
    return total


def main() -> None:
    answer = add(2, 3)
    Path(sys.argv[1]).write_text(str(answer) + os.linesep)


main()
";

/// which `.by` line each generated line of [`GENERATED`] came from, zero-based
/// on both sides
///
/// `None` is prelude. the two `import` lines of [`SOURCE`] have no counterpart
/// here on purpose: the transpiler emits its own imports and drops the source's,
/// which is why a line table is not an offset
#[must_use]
pub fn line_table() -> Vec<Option<u32>> {
    vec![
        // the six line prelude, which no `.by` line is behind
        None,
        None,
        None,
        None,
        None,
        None,
        Some(0), // def add
        Some(1), // total = a + b
        Some(2), // return total
        Some(3),
        Some(4),
        // the `.by`'s comment is line 5 and became nothing, so the next
        // generated line skips it — this is why a line table is not an offset
        Some(6), // def main
        Some(7), // answer = add(2, 3)
        Some(8), // print(answer), which became a write_text
        Some(9),
        Some(10),
        Some(11), // main()
    ]
}

/// a `.by` whose call goes through a helper the transpiler wrote on its own
///
/// `apply` is what a lowering or a runtime check puts between a call and its
/// callee — `by` emits `_soundness_iter`, `_LazyFrom.__getattr__` and others
/// like it — and `by run` compiles it onto line 0 of the `.by`, because no line
/// of the `.by` is behind it
pub const THROUGH: &str = "\
def double(x: int) -> int:
    return x * 2


def main() -> None:
    seed = fetch(4)  # through a helper that calls nothing of the program's
    value = apply(double, seed)  # through the helper
    print(value)


main()
";

/// the python `by` would have transpiled [`THROUGH`] to, helper first
pub const THROUGH_GENERATED: &str = "\
def fetch(x):
    return inner(x)
def inner(x):
    return x
def apply(f, x):
    return f(x)


def double(x: int) -> int:
    return x * 2


def main() -> None:
    seed = fetch(4)
    value = apply(double, seed)
    print(value)


main()
";

/// which `.by` line each line of [`THROUGH_GENERATED`] came from
#[must_use]
pub fn through_table() -> Vec<Option<u32>> {
    vec![
        // the helpers, which no `.by` line is behind
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(0), // def double
        Some(1), // return x * 2
        Some(2),
        Some(3),
        Some(4), // def main
        Some(5), // seed = fetch(4)
        Some(6), // value = apply(double, seed)
        Some(7), // print(value)
        Some(8),
        Some(9),
        Some(10), // main()
    ]
}

/// a basedpython build directory: the `.by`, the python, and the map
///
/// the fields are public because the tests assert about the paths themselves —
/// that a frame names the `.by` and not the `.py` is the whole point of most of
/// them — and an accessor per field would be ceremony over a fixture.
pub struct Build {
    directory: tempfile::TempDir,
    /// the `.by` a person wrote
    pub source: PathBuf,
    /// the python `by` transpiled it to, which is what the interpreter runs
    pub generated: PathBuf,
    /// where the program writes its answer, so a stop is provable
    pub marks: PathBuf,
}

/// a path as a source map carries one
///
/// the map's strings take `\\` and `\"`, and **a windows path is full of the
/// first**: written raw, `C:\Users\…` reaches bpd's parser as `\C` and the
/// whole build is refused — by name, with a line and a column, which is the
/// parser doing its job about a map this file wrote badly
fn in_a_map(path: &Path) -> String {
    path.display()
        .to_string()
        .replace('\\', r"\\")
        .replace('"', "\\\"")
}

impl Build {
    /// the build of [`SOURCE`], [`GENERATED`] and [`line_table`]
    #[must_use]
    pub fn demo() -> Self {
        Self::pair(SOURCE, GENERATED, &line_table())
    }

    /// the build of [`THROUGH`], [`THROUGH_GENERATED`] and [`through_table`]
    #[must_use]
    pub fn through() -> Self {
        Self::pair(THROUGH, THROUGH_GENERATED, &through_table())
    }

    /// a build of `by` and `py`, mapped by `lines`
    ///
    /// `lines` is which `.by` line each generated line came from, zero-based on
    /// both sides, `None` for a generated line no source line is behind.
    #[must_use]
    pub fn pair(by: &str, py: &str, lines: &[Option<u32>]) -> Self {
        let directory = tempfile::tempdir().expect("a temporary directory");
        // canonicalised for the reason every fixture in this suite is: a
        // temporary directory is under `/var` on macos and `/tmp` names it
        // through a symlink, and the map's own paths would then be a third
        // spelling of the same file
        let root = bpd_core::path::resolved(directory.path()).expect("the directory was just made");
        let source = root.join("demo.by");
        let generated = root.join("demo.py");
        std::fs::write(&source, by).expect("the `.by` is written");
        std::fs::write(&generated, py).expect("the generated python is written");
        let build = Self {
            directory,
            source,
            generated,
            marks: root.join("answer.txt"),
        };
        build.write_map(lines);
        build
    }

    /// write `_by_sourcemap.py` with digests that are true of what is on disk
    ///
    /// `lines` is which `.by` line each generated line came from, as
    /// [`Self::pair`] takes it. a generated line that is its `.by` line's text
    /// exactly is copied whole, so its columns are one run of that line, as
    /// `by` writes for text it copied; every other line is the transpiler's
    pub fn write_map(&self, lines: &[Option<u32>]) {
        let by = std::fs::read_to_string(&self.source).expect("the `.by` was written");
        let py = std::fs::read_to_string(&self.generated).expect("the python was written");
        let by: Vec<&str> = by.lines().collect();
        let runs: Vec<Vec<ColumnRun>> = py
            .lines()
            .enumerate()
            .map(|(index, text)| match lines.get(index).copied().flatten() {
                Some(line) if !text.is_empty() && by.get(line as usize) == Some(&text) => {
                    let width = u32::try_from(text.len()).expect("a fixture's line fits");
                    vec![(0, width, Some((line, 0)))]
                }
                _ => Vec::new(),
            })
            .collect();
        self.write_map_with(lines, &runs);
    }

    /// [`Self::write_map`], with each generated line's column runs given:
    /// `(start, end, from)`, with `from` the zero-based `.by` line and column
    /// the text was copied from, or `None` for a qualifier. a line past the
    /// last one `runs` holds has none, and every column of it is the
    /// transpiler's
    pub fn write_map_with(&self, lines: &[Option<u32>], runs: &[Vec<ColumnRun>]) {
        std::fs::write(
            self.root().join(MAP_FILENAME),
            format!(
                "# generated by `by run` — maps transpiled python frames to .by source\n\
                 SOURCEMAP = {{\n    \"{generated}\": (\"{source}\", {table}),\n}}\n\n\
                 DIGESTS = {{\n    \"{generated}\": {{\"by\": \"{by}\", \"py\": \"{py}\"}},\n}}\n\n\
                 COLUMNS = {{\n    \"{generated}\": {columns},\n}}\n\n\
                 {unnamed}",
                generated = in_a_map(&self.generated),
                source = in_a_map(&self.source),
                table = packed_line_table(lines),
                by = digest(&self.source),
                py = digest(&self.generated),
                columns = packed_columns(runs),
                unnamed = NAMES_NONE_OF_ITS_OWN,
            ),
        )
        .expect("the map is written");
    }

    /// add `LAUNCHER` and `BY_CODE` to the map, as `by` writes them since
    /// `f566374c`: the runner, and every file of `by`'s own python in the tree
    ///
    /// spelled through the temporary directory as it was **handed out**, not
    /// canonicalised — which is what `by` writes, and on macos that is
    /// `/var/folders/…` while the interpreter compiles the same file as
    /// `/private/var/folders/…`. a reader comparing strings is wrong there
    pub fn name_bys_own(&self, by_code: &[&str]) {
        let spelled = |name: &str| in_a_map(&self.directory.path().join(name));
        let files: Vec<String> = by_code
            .iter()
            .map(|name| format!("    \"{}\",\n", spelled(name)))
            .collect();
        let map = std::fs::read_to_string(self.root().join(MAP_FILENAME))
            .expect("the map was written with the build");
        let named = format!(
            "LAUNCHER = \"{}\"\n\nBY_CODE = [\n{}]\n",
            spelled("_by_runner.py"),
            files.concat()
        );
        let map = map
            .strip_suffix(NAMES_NONE_OF_ITS_OWN)
            .map(|tables| format!("{tables}{named}"))
            .expect("`write_map_with` ends the map naming none of `by`'s own");
        std::fs::write(self.root().join(MAP_FILENAME), map).expect("the map is written");
    }

    /// `by run`'s runner, written into the build — the program `by run` starts
    ///
    /// launched with [`Self::arguments`], it runs [`Self::module`] as
    /// `__main__` exactly as `by run` would, compiled as its `.by`. it is also
    /// what puts frames **under** the build on the stack: the runner itself and
    /// the import machinery it goes through, none of which is basedpython
    #[must_use]
    pub fn runner(&self) -> PathBuf {
        self.runner_of_project(&self.root(), &[])
    }

    /// [`Self::runner`], for a build whose project lives at `root` and which
    /// carried each `(copy, project file)` in `carried`: the copy's path
    /// relative to the tree, and the hand-written `.py` it is a copy of. the
    /// project file is written as `by run` writes it for a staged tree
    #[must_use]
    pub fn runner_of_project(&self, root: &Path, carried: &[(&str, &Path)]) -> PathBuf {
        let carried = carried
            .iter()
            .map(|(copy, source)| {
                format!(
                    "\"{}\": \"{}\"",
                    in_a_map(Path::new(copy)),
                    in_a_map(source)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        std::fs::write(
            self.root().join(PROJECT_FILENAME),
            format!(
                "# generated by `by run` — the project this program runs from\n\
                 ROOT = \"{}\"\n\
                 CARRIED = {{{carried}}}\n\
                 IN_PLACE = False\n\
                 PACKAGES = []\n\
                 ROOTS = []\n\
                 BY = None\n\
                 PYTHONPATH = None\n\
                 EXTENSIONS = {{}}\n",
                in_a_map(root)
            ),
        )
        .expect("the project file is written");
        let path = self.root().join("_by_runner.py");
        std::fs::write(&path, RUNNER).expect("the runner is written");
        path
    }

    /// the module the build's `.by` is, which is what `by run` is asked to run
    #[must_use]
    pub fn module(&self) -> String {
        self.generated
            .file_stem()
            .expect("the generated python has a name")
            .to_string_lossy()
            .into_owned()
    }

    /// what [`Self::runner`] is started with to run `module`: its name, and the
    /// file the program writes its answer to
    #[must_use]
    pub fn arguments_running(&self, module: &str) -> Vec<OsString> {
        vec![module.into(), self.marks.clone().into_os_string()]
    }

    /// [`Self::arguments_running`] the build's own module
    #[must_use]
    pub fn arguments(&self) -> Vec<OsString> {
        self.arguments_running(&self.module())
    }

    /// the build directory, canonicalised — the directory `bpd` finds the map in
    #[must_use]
    pub fn root(&self) -> PathBuf {
        bpd_core::path::resolved(self.directory.path())
            .expect("the directory is there for the life of the build")
    }

    /// what the program wrote, which is empty until it has run past the stop
    #[must_use]
    pub fn answer(&self) -> String {
        std::fs::read_to_string(&self.marks).unwrap_or_default()
    }
}

/// a program `by run --in-place` runs: the project, and the run directory in
/// the run cache its runner and map are in
///
/// the layout is the one `by_stage::run_cache` writes. the `.by` is in the
/// project and stays there; its transpile is an object of the cache, beside the
/// run directory rather than in it; and the runner, the map and `_by_project.py`
/// — whose `IN_PLACE` is what tells the runner it runs in place — are in the
/// run directory. the runner is started with `--path` for the project, which is
/// where python finds the program's modules, as `by run --in-place` starts it
pub struct InPlace {
    cache: tempfile::TempDir,
    /// the project's directory, canonicalised
    pub project: PathBuf,
    /// the `.by` a person wrote, in the project
    pub source: PathBuf,
    /// its transpile, in the cache's objects
    pub generated: PathBuf,
    /// where the program writes its answer, so a stop is provable
    pub marks: PathBuf,
    /// the directories above the `.by` the checker reads as packages without
    /// an initializer — `PACKAGES`, and what `by retranspile` answers for it
    packages: Vec<PathBuf>,
}

impl InPlace {
    /// a run of `by`, transpiled to `py` and mapped by `lines`, as [`Build::pair`]
    /// takes them, the `.by` at the top of the project: module `demo`
    #[must_use]
    pub fn pair(by: &str, py: &str, lines: &[Option<u32>]) -> Self {
        Self::laid_out(None, by, py, lines)
    }

    /// [`Self::pair`], the `.by` in `package`, a directory of the project with
    /// no initializer which the checker reads as a package, and the program
    /// imports as one: module `<package>.demo`
    #[must_use]
    pub fn pair_in_package(package: &str, by: &str, py: &str, lines: &[Option<u32>]) -> Self {
        Self::laid_out(Some(package), by, py, lines)
    }

    fn laid_out(package: Option<&str>, by: &str, py: &str, lines: &[Option<u32>]) -> Self {
        let cache = tempfile::tempdir().expect("a temporary directory");
        let root = bpd_core::path::resolved(cache.path()).expect("the directory was just made");
        let project = root.join("project");
        let objects = root.join("objects").join("de");
        for directory in [
            &project,
            &objects,
            &root.join("runs").join("run").join("boot"),
            // where each python of the program takes the run directory's lock
            &root.join("locks"),
        ] {
            std::fs::create_dir_all(directory).expect("the run cache's directories are made");
        }
        let packages: Vec<PathBuf> = package
            .map(|package| project.join(package))
            .into_iter()
            .collect();
        let directory = packages.first().unwrap_or(&project);
        std::fs::create_dir_all(directory).expect("the package's directory is made");
        let source = directory.join("demo.by");
        let generated = objects.join("mo.py");
        std::fs::write(&source, by).expect("the `.by` is written");
        std::fs::write(&generated, py).expect("the transpile is written");
        let run = Self {
            cache,
            project: project.clone(),
            source,
            generated,
            marks: project.join("answer.txt"),
            packages,
        };
        run.write_map(lines);
        std::fs::write(
            run.run().join(PROJECT_FILENAME),
            format!(
                "# generated by `by run` — the project this program runs from\n\
                 ROOT = \"{project}\"\n\
                 IN_PLACE = True\n\
                 PACKAGES = [{packages}]\n\
                 DIRECTORIES = [{directories}]\n\
                 MODULES = [{modules}]\n\
                 LEFT_OUT = []\n\
                 TOP_LEVEL = [{top_level}]\n\
                 RUNTIME_PACKAGES = []\n\
                 EXTRA_PATHS = []\n\
                 ROOTS = [\"{project}\"]\n\
                 BY = \"{by}\"\n\
                 EXTENSIONS = {{}}\n\
                 BUILD_MANIFEST = \".by-manifest\"\n",
                project = in_a_map(&project),
                // the project's directories and modules the build lays out, which
                // the runner imports a module of the project out of: the `.by`,
                // and the entry module beside it a test writes as `entry.py`
                directories = std::iter::once(&project)
                    .chain(&run.packages)
                    .map(|directory| format!("\"{}\"", in_a_map(directory)))
                    .collect::<Vec<_>>()
                    .join(", "),
                modules = [run.source.clone(), project.join("entry.py")]
                    .iter()
                    .map(|module| format!("\"{}\"", in_a_map(module)))
                    .collect::<Vec<_>>()
                    .join(", "),
                top_level = [run.module().split('.').next().unwrap_or("demo"), "entry",]
                    .iter()
                    .map(|name| format!("\"{name}\""))
                    .collect::<Vec<_>>()
                    .join(", "),
                packages = run
                    .packages
                    .iter()
                    .map(|package| format!("\"{}\"", in_a_map(package)))
                    .collect::<Vec<_>>()
                    .join(", "),
                // a `by` that is not there: the runner runs it to transpile a
                // module saved since the run as the program imports it, and
                // says why it could not. a test that saves a `.by` has its
                // transpile made by [`Self::retranspiled`] instead
                by = in_a_map(&root.join("no-by-here")),
            ),
        )
        .expect("the project file is written");
        std::fs::write(run.run().join("_by_runner.py"), RUNNER_IN_PLACE)
            .expect("the runner is written");
        std::fs::write(run.run().join("boot").join("_by_boot.py"), BOOT)
            .expect("the bootstrap is written");
        std::fs::write(
            run.run().join("boot").join("sitecustomize.py"),
            BOOT_SITECUSTOMIZE,
        )
        .expect("the bootstrap's `sitecustomize` is written");
        run
    }

    /// the run directory, where the runner and the map are — the directory
    /// `bpd` finds the map in
    #[must_use]
    pub fn run(&self) -> PathBuf {
        bpd_core::path::resolved(self.cache.path())
            .expect("the directory is there for the life of the run")
            .join("runs")
            .join("run")
    }

    /// `by run`'s runner, the program `by run --in-place` starts
    #[must_use]
    pub fn runner(&self) -> PathBuf {
        self.run().join("_by_runner.py")
    }

    /// what [`Self::runner`] is started with to run `module` of the project:
    /// the module's name, and the file the program writes its answer to. the
    /// runner puts the project's module roots, `ROOTS`, on `sys.path` itself
    #[must_use]
    pub fn arguments_running(&self, module: &str) -> Vec<OsString> {
        vec![module.into(), self.marks.clone().into_os_string()]
    }

    /// write the run's map, with digests that are true of what is on disk
    fn write_map(&self, lines: &[Option<u32>]) {
        std::fs::write(
            self.run().join(MAP_FILENAME),
            format!(
                "# generated by `by run` — maps transpiled python frames to .by source\n\
                 SOURCEMAP = {{\n    \"{generated}\": (\"{source}\", {table}),\n}}\n\n\
                 DIGESTS = {{\n    \"{generated}\": {{\"by\": \"{by}\", \"py\": \"{py}\"}},\n}}\n\n\
                 COLUMNS = {{}}\n\n\
                 LAUNCHER = \"{launcher}\"\n\n\
                 BY_CODE = [\n    \"{launcher}\",\n    \"{boot}\",\n    \"{sitecustomize}\",\n]\n",
                generated = in_a_map(&self.generated),
                source = in_a_map(&self.source),
                table = packed_line_table(lines),
                by = digest(&self.source),
                py = digest(&self.generated),
                launcher = in_a_map(&self.runner()),
                boot = in_a_map(&self.run().join("boot").join("_by_boot.py")),
                sitecustomize = in_a_map(&self.run().join("boot").join("sitecustomize.py")),
            ),
        )
        .expect("the map is written");
    }

    /// what `by retranspile` answers for the `.by` as it is on disk now,
    /// transpiled to `py` with `lines`: the transpile written into the run
    /// directory's `retranspiled/`, and the entry as the map's tables spell one
    ///
    /// the transpile is written rather than made, for the reason every fixture
    /// in this suite is: what is under test is bpd's half
    #[must_use]
    pub fn retranspiled(&self, py: &str, lines: &[Option<u32>]) -> Retranspiled {
        let directory = self.run().join("retranspiled").join("ab");
        std::fs::create_dir_all(&directory).expect("the run directory's `retranspiled/` is made");
        let key = directory.join("cd.py");
        std::fs::write(&key, py).expect("the transpile is written");
        let packed = packed_line_table(lines);
        Retranspiled {
            source: self.source.clone(),
            key: key.clone(),
            by_path: self.source.clone(),
            lines: packed.trim_matches('"').to_owned(),
            columns: String::new(),
            digests: RetranspiledDigests {
                by: digest(&self.source),
                py: digest(&key),
            },
            packages: self.packages.clone(),
        }
    }

    /// the name the program imports the `.by` under
    #[must_use]
    pub fn module(&self) -> String {
        match self.packages.first() {
            Some(package) => format!(
                "{}.demo",
                package
                    .file_name()
                    .expect("a package is a directory with a name")
                    .to_string_lossy()
            ),
            None => "demo".to_owned(),
        }
    }

    /// what the program wrote, which is empty until it has run past the stop
    #[must_use]
    pub fn answer(&self) -> String {
        std::fs::read_to_string(&self.marks).unwrap_or_default()
    }
}

/// the sha-256 of a file, as `_by_sourcemap.py` writes one
fn digest(path: &Path) -> String {
    use sha2::Digest as _;
    use std::fmt::Write as _;

    let bytes = std::fs::read(path).expect("a file this fixture just wrote");
    let mut out = String::from("sha256:");
    for byte in sha2::Sha256::digest(&bytes) {
        write!(out, "{byte:02x}").expect("a `String` grows to fit");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{ColumnRun, packed_columns, packed_line_table};

    /// a map written here is a map `by` writes: the line table and columns `by`
    /// bb1fdd2a wrote for one module of a `by run`, packed again from the table
    /// and the runs they hold, come out as the same text
    #[test]
    fn a_map_is_packed_as_by_packs_it() {
        let lines = [
            None,
            None,
            None,
            None,
            None,
            Some(0),
            Some(1),
            Some(2),
            Some(3),
            Some(4),
            Some(5),
            Some(6),
        ];
        assert_eq!(packed_line_table(&lines), "\"-,-,-,-,-,0,1,2,3,4,5,6\"");
        let mut runs: Vec<Vec<ColumnRun>> = vec![Vec::new(); 12];
        runs[6] = vec![(0, 10, Some((1, 0)))];
        runs[9] = vec![(0, 8, Some((4, 0))), (11, 42, Some((4, 15)))];
        runs[10] = vec![
            (0, 7, Some((5, 0))),
            (7, 16, None),
            (16, 37, Some((5, 7))),
            (53, 59, Some((5, 28))),
            (65, 67, Some((5, 34))),
        ];
        runs[11] = vec![
            (17, 46, Some((6, 0))),
            (63, 75, Some((6, 29))),
            (81, 82, Some((6, 41))),
        ];
        assert_eq!(
            packed_columns(&runs),
            "\";;;;;;0 10 1 0;;;0 8 4 0,11 42 4 15;0 7 5 0,7 16,16 37 5 7,53 59 5 28,\
             65 67 5 34;17 46 6 0,63 75 6 29,81 82 6 41;\""
        );
    }
}
