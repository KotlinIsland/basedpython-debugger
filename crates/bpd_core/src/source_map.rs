//! the `.by` a generated python line came from, and the proof it still is
//!
//! basedpython transpiles `.by` to `.py` and the interpreter runs the `.py`. so
//! every location the interpreter reports is a location in a file the user did
//! not write, and the layer that makes the two views agree is this one
//!
//! it is the single easiest place in a debugger to be quietly wrong, and
//! `docs/development/source-mapping.md` states the rule it holds to:
//! **a map either resolves a location or it errors**. there is
//! no identity fallback here and there will not be one. a fallback that returned
//! the raw line when the map had no entry would produce a location that points
//! at the wrong line of the wrong file and looks exactly like a correct one
//!
//! ## what is read
//!
//! `by run` transpiles into a build directory and writes [`MAP_FILENAME`] beside
//! the python it generated. that file carries two tables, both keyed by the
//! generated `.py` path:
//!
//! ```python
//! SOURCEMAP = {
//!     "/tmp/.tmpXXXX/demo.py": ("/abs/demo.by", "-,-,0,1,2"),
//! }
//!
//! DIGESTS = {
//!     "/tmp/.tmpXXXX/demo.py": {"by": "sha256:…", "py": "sha256:…"},
//! }
//! ```
//!
//! and a third, `COLUMNS`, which says which columns of each generated line are
//! the `.by`'s own text — see `docs/development/source-mapping.md`
//!
//! the line table holds, for each **generated** line in order, the zero-based
//! `.by` line it came from — or `-` where the transpiler emitted prelude that no
//! `.by` line is behind — joined by `,`. that `-` is the provenance, and it
//! is why a generated line with no source is an answer this module can give
//! rather than a gap it has to guess across
//!
//! ## why the digests decide everything
//!
//! a map describes a **pair** of files and its lines are true only while both
//! are still the ones it was built from. an editor that saves the `.by` after
//! the transpile leaves the map describing a pair that no longer exists — and it
//! goes on resolving lines with total confidence. that is a wrong answer rather
//! than a missing one, which is the failure a source map exists to prevent
//!
//! so [`SourceMap::load`] recomputes both digests from the files on disk and
//! refuses the whole map when any of them has moved. the refusal names every
//! file that changed. it is the **whole** map rather than the entry, because a
//! build with a stale file in it is a stale build: the fix is to transpile
//! again, and a debugger that went on mapping the other forty-nine files would
//! be inviting exactly the confusion the digest was added to end
//!
//! nothing here runs the generated python or imports the map. bpd reads the
//! bytes, hashes the bytes, and parses the two tables itself — see the private
//! `literal` module,
//! which accepts the literal subset the emitter writes and refuses everything
//! else by name

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

mod literal;

pub use literal::ParseError;

/// the file `by run` writes beside the python it generated
pub const MAP_FILENAME: &str = "_by_sourcemap.py";

/// the module `by`'s runner imports the map as, and keeps in `sys.modules` for
/// as long as the program runs
pub const MAP_MODULE: &str = "_by_sourcemap";

/// the map a program bpd attached to runs with, as its agent found it
///
/// a launch finds the map in the directory the program runs out of, because
/// bpd is the one starting it. a program bpd attached to was started by
/// somebody else, and the map it runs with is the one its runner imported:
/// both of `by`'s runners import [`MAP_MODULE`] before the program's first
/// line and never let it go. the agent reports where that module came from
/// and nothing more. the engine decides whether it is a map, and
/// [`SourceMap::load`] hashes both files of every pair, as it does for a
/// launch
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum LoadedMap {
    /// no [`MAP_MODULE`] in `sys.modules`: not a basedpython build
    Nothing,
    /// the file its [`MAP_MODULE`] module was loaded from
    From(PathBuf),
    /// a [`MAP_MODULE`] whose file cannot be read off it
    Unplaced {
        /// what about it stopped the file being read
        why: String,
    },
}

/// the file `by run` writes beside the map naming the project the tree was
/// staged from, and every hand-written `.py` it copied in — see
/// [`SourceMap::carried_from`]
pub const PROJECT_FILENAME: &str = "_by_project.py";

/// the digest algorithm this reader can recompute
///
/// the algorithm is named in the value on purpose, so upstream can change it
/// without breaking a reader. a reader that met one it did not know and compared
/// the hex anyway would be comparing something it could never have produced, so
/// meeting one is a refusal — see [`MapError::UnknownDigest`]
const ALGORITHM: &str = "sha256";

/// a location, as a file and a **one-based** line
///
/// one-based because that is what every other location in `bpd` is, and what a
/// person counting lines in an editor means. the tables in [`MAP_FILENAME`] are
/// zero-based, and converting at the edge is why nothing downstream has to
/// remember which kind it is holding
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Located {
    /// the file the location is in
    pub file: PathBuf,
    /// the line of it, counting from one
    pub line: u32,
}

/// one `.by`/`.py` pair the map describes, and the rule between them
///
/// **the whole translation lives here**, in one type, because there are two
/// places that apply it. `bpd` maps a breakpoint on its way in and a binding on
/// its way back out; the agent maps every location it reports, from a table it
/// is sent. two implementations of "which `.by` line is this" would be two
/// answers about one location, which is the failure this module exists to
/// prevent — so the agent is sent one of these rather than a table and a
/// description of what to do with it
///
/// it carries no digest of the generated python and there is no constructor
/// that checks one. **verification is `bpd`'s, out of process**: it hashes both
/// files before [`SourceMap::load`] returns, and the debuggee never decides
/// that a map is trustworthy. [`Self::digest`] is the `.by`'s alone, and it is
/// here for the one thing the agent does that `bpd` cannot — reading the
/// program's own filesystem, at the moment it is asked, to show the source
/// around a line
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct MappedFile {
    /// the generated python, canonicalised
    pub generated: PathBuf,
    /// the `.by` it was transpiled from, canonicalised
    pub source: PathBuf,
    /// the digest of the `.by`, as [`MAP_FILENAME`] wrote it
    ///
    /// `bpd` recomputed it before this value existed. it is carried on so that
    /// anything reading the `.by` **later** can check it again, which is the
    /// difference between showing a user their source and showing them a file
    /// that has since been edited
    pub digest: String,
    /// indexed by zero-based generated line, holding the zero-based `.by` line
    ///
    /// `None` is prelude the transpiler emitted that no `.by` line is behind
    pub lines: Vec<Option<u32>>,
    /// which byte columns of each generated line are the `.by`'s own text,
    /// indexed by zero-based generated line — the map's `COLUMNS`
    ///
    /// a line past the last one this holds, and every line of a file the table
    /// has no entry for, has no runs: every column of it is the transpiler's,
    /// which is what the runner reads it as
    pub columns: Vec<Vec<Run>>,
}

/// one run of a generated line's columns — `(start, end, by_line, by_column)`
/// in the map, every number zero-based and every column a byte offset
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Run {
    /// the first column of the generated line the run covers
    pub start: u32,
    /// the column after the last one it covers
    pub end: u32,
    /// where in the `.by` its text was copied from, as `(line, column)`
    ///
    /// `None` for a qualifier the transpiler wrote in front of the author's
    /// name — `_by_lazy.` — which reads the object the name did
    pub from: Option<(u32, u32)>,
}

impl MappedFile {
    /// the `.by` line a generated line came from
    ///
    /// the direction a frame, a stop and a traceback go, and every failure is
    /// an [`Unmapped`] naming a file rather than a line
    pub fn to_source(&self, line: u32) -> Result<u32, Unmapped> {
        let covered = u32::try_from(self.lines.len()).unwrap_or(u32::MAX);
        // a line is one-based here and the table is zero-based. line 0 is not a
        // line any file has, and it is the caller's own confusion rather than a
        // property of the map, so it is the same answer as a line past the end
        let index = line.checked_sub(1).filter(|index| *index < covered);
        let Some(index) = index else {
            return Err(Unmapped::PastTheEnd {
                file: self.generated.clone(),
                line,
                covered,
            });
        };
        match self.lines[index as usize] {
            Some(source) => Ok(source + 1),
            None => Err(Unmapped::NoSourceLine {
                file: self.generated.clone(),
                line,
                source: self.source.clone(),
            }),
        }
    }

    /// the generated line a `.by` line becomes
    ///
    /// the direction a breakpoint goes, and the map is forward-only, so this is
    /// a search rather than a lookup. the rule it applies, in two steps that are
    /// each worth stating:
    ///
    /// 1. the `.by` line asked for, or the **next one after it** that the
    ///    transpiler generated anything for. a blank line and a comment generate
    ///    nothing, and a location on one moves forward exactly as it does in
    ///    ordinary python
    /// 2. among the generated lines that `.by` line became — one source line can
    ///    become several — the **first**, because landing anywhere but the first
    ///    would be landing in the middle of a statement
    ///
    /// what makes step 1 safe is that the caller maps the answer back. the
    /// interpreter may move a breakpoint on again to reach an executable line,
    /// and mapping that answer through [`Self::to_source`] is what makes the
    /// report of where it went a true one rather than the line that was asked
    /// for
    pub fn to_generated(&self, line: u32) -> Result<u32, Unmapped> {
        let wanted = line.saturating_sub(1);
        let target = self
            .lines
            .iter()
            .flatten()
            .copied()
            .filter(|candidate| *candidate >= wanted)
            .min();
        let Some(target) = target else {
            return Err(Unmapped::NoGeneratedLine {
                file: self.source.clone(),
                requested: line,
                last_mapped: self.last_source_line().map(|last| last + 1),
            });
        };
        let index = self
            .lines
            .iter()
            .position(|entry| *entry == Some(target))
            .unwrap_or_else(|| {
                unreachable!("`target` was taken from the table, so the table holds it")
            });
        Ok(u32::try_from(index + 1).unwrap_or(u32::MAX))
    }

    /// whether the `.by` on disk is still the one this pair was transpiled
    /// from, read and hashed now
    ///
    /// `bpd` checked it when the map was read, and a `.by` can be saved at any
    /// moment after: a debugger reporting a line out of [`Self::to_source`]
    /// some time later asks again, or reports a line of a file that has moved
    /// under it. a `.by` that cannot be read is not one this can vouch for
    /// either
    ///
    /// # errors
    ///
    /// [`Unmapped::SourceChanged`] when the file holds something else, or
    /// cannot be read
    pub fn source_unchanged(&self) -> Result<(), Unmapped> {
        match std::fs::read(&self.source) {
            Ok(bytes) if digest(&bytes) == self.digest => Ok(()),
            _ => Err(Unmapped::SourceChanged {
                file: self.generated.clone(),
                source: self.source.clone(),
            }),
        }
    }

    /// the last `.by` line anything was generated for, if any
    fn last_source_line(&self) -> Option<u32> {
        self.lines.iter().flatten().copied().max()
    }
}

/// what the source map said about a location that is being reported
///
/// carried beside a location rather than replacing it: a client that shows the
/// `.by` is showing the truth, one that shows the generated python is too, and
/// what neither is doing is inventing a third location out of the two
///
/// `None` — no `Mapping` at all — is the ordinary case. the location is the
/// interpreter's own and nothing mapped it, which is every location of a
/// program that is not basedpython, every location of a file this build did
/// not generate — the standard library, a dependency, the `_by_runner.py` shim
/// `by run` starts — and every location of a module `by run` compiled as its
/// `.by`, which the interpreter already reports as the `.by`. a mapping is made
/// for a module running as the generated python, because a loader of the
/// program's own compiled it instead
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "mapped", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Mapping {
    /// the location beside this is `.by` source, and the interpreter is here
    ///
    /// the generated location is not shown by default and is one field away,
    /// which is what a user who does not believe the debugger needs
    FromSource {
        /// where the interpreter really is
        generated: Located,
    },

    /// the location beside this is generated python, and this is why
    ///
    /// the map covers the file and has no `.by` line for that line of it —
    /// prelude, a lowering's own scaffolding, an import the source never wrote.
    /// reporting a `.by` line here would be the debugger inventing one, and
    /// reporting the generated location **without saying so** would leave a
    /// temporary path in front of a user with nothing to explain it
    InGeneratedPython {
        /// what the map said, which names the file and the line
        reason: Unmapped,
    },
}

impl std::fmt::Display for Mapping {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FromSource { generated } => write!(
                formatter,
                "basedpython source. the interpreter is at `{}` line {}, which \
                 is the python `by` generated from it",
                generated.file.display(),
                generated.line
            ),
            Self::InGeneratedPython { reason } => {
                write!(formatter, "generated python, not `.by` source: {reason}")
            }
        }
    }
}

/// a verified map from generated python back to the `.by` it came from
///
/// there is no way to build one that has not been checked. [`SourceMap::load`]
/// and the two that read it again verify before they return, so a value of this
/// type is itself the evidence that the pairs of files it describes were the
/// pairs it was built from when it was read
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceMap {
    /// the build directory this was read out of
    ///
    /// kept because a map can be read **again**. staging one file of a build
    /// into the tree again rewrites [`MAP_FILENAME`] beside it, and reloading it
    /// means going back to the directory it came from — a caller that had to
    /// remember which one that was would be a second place the answer lives
    directory: PathBuf,
    /// keyed by the canonical generated path, so a lookup is one comparison
    pairs: BTreeMap<PathBuf, MappedFile>,
    /// the runner the map names as `LAUNCHER`, canonical, when it names one
    launcher: Option<PathBuf>,
    /// every file the map names in `BY_CODE`, canonical: `by`'s own python in
    /// the tree, none of it the program's
    by_code: Vec<PathBuf>,
    /// each hand-written `.py` copied into the tree, by its canonical path
    /// there, with the project file the runner compiles it as
    carried: BTreeMap<PathBuf, PathBuf>,
    /// whether the program runs in place, `by run --in-place`, as
    /// [`PROJECT_FILENAME`]'s `IN_PLACE` says
    in_place: bool,
    /// what `by retranspile` answered for each module transpiled again since
    /// the run directory was written, the latest for each `.by`, by its
    /// canonical path — read again with the map, because the map on disk
    /// never holds them. see [`Self::retranspiled`]
    retranspiled: BTreeMap<PathBuf, Retranspiled>,
}

/// one `.by` module `by retranspile` transpiled again, as it answers it
///
/// a program `by run --in-place` runs transpiles a module whose `.by` was saved
/// since the run again as it imports it, by running `by retranspile` itself,
/// and adds what it answers to the tables it holds. the map in the run directory
/// is never rewritten, so a debugger that is to compile a module as the program
/// does is handed the same answer — by whoever ran `by retranspile` — and checks
/// it as it checks the map: [`SourceMap::retranspiled`]
///
/// the names and the shape are `by`'s, so an answer is handed on as it came
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Retranspiled {
    /// the file `by retranspile` was asked about, as it was named — relative
    /// to wherever it was run, which bpd is not told. it is part of the answer
    /// as printed, and nothing is located by it: [`Self::by_path`] is the `.by`
    /// `by` resolved and transpiled
    pub source: PathBuf,
    /// where the transpile is: the entry's key in each of the map's tables
    pub key: PathBuf,
    /// the `.by`, as the map names it
    pub by_path: PathBuf,
    /// the line table, packed as `SOURCEMAP` packs it
    pub lines: String,
    /// the columns, packed as `COLUMNS` packs them
    pub columns: String,
    /// the entry of `DIGESTS`: the `.by` that was read and the python written
    pub digests: RetranspiledDigests,
    /// the directories above the module that the checker reads as packages
    /// without an initializer, which the runner adds to the ones it imports as
    /// packages rather than as python's namespace packages — a module added
    /// since the run started can be in one the run did not know of
    ///
    /// kept with the answer and taken again with it, and acted on by nothing
    /// of bpd's: whether a directory is imported as a package decides what the
    /// program's import does, which bpd never does, and changes neither a line
    /// a frame of the module is at nor the code a replacement compiles. the
    /// runner reads it from the same answer when the program imports the module
    pub packages: Vec<PathBuf>,
}

/// the digests of one [`Retranspiled`], algorithm prefix and all
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetranspiledDigests {
    /// of the `.by` bytes `by` read
    pub by: String,
    /// of the python bytes it wrote
    pub py: String,
}

/// why a location has no counterpart, which is never answered with a guess
///
/// every variant names the file it is about, because the thing a person does
/// with one of these is go and look at that file. `#[non_exhaustive]` for the
/// reason [`crate::Unbound`] is: a reason added later must not silently join a
/// client's catch-all arm
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "unmapped", rename_all = "snake_case")]
#[non_exhaustive]
pub enum Unmapped {
    /// no entry of the map is about this file at all
    ///
    /// asked of a `.py` this means the interpreter is running python the build
    /// did not generate — the standard library, a dependency, anything the
    /// transpiler never saw. asked of a `.by` it means the file is not part of
    /// this build
    NotInTheMap {
        /// the file as it was asked about
        file: PathBuf,
    },

    /// the generated file has no such line
    ///
    /// the map's table covers the file the transpiler wrote, so a line past its
    /// end is a line of a **different** file with the same name. it is reported
    /// rather than resolved, because the digests said the two agreed and this
    /// says they do not
    PastTheEnd {
        /// the generated file
        file: PathBuf,
        /// the line that was asked about
        line: u32,
        /// how many lines the map covers
        covered: u32,
    },

    /// the transpiler emitted this line and no `.by` line is behind it
    ///
    /// prelude, a lowering's own scaffolding, an import the source never wrote.
    /// the map says so itself — this is the `None` in its table — so it is a
    /// fact rather than a gap, and reporting it as a `.by` line would be the
    /// debugger inventing a line the user never wrote
    NoSourceLine {
        /// the generated file
        file: PathBuf,
        /// the generated line, counting from one
        line: u32,
        /// the `.by` the rest of that file came from
        source: PathBuf,
    },

    /// the `.by` on disk is no longer the one the generated file was
    /// transpiled from
    ///
    /// the map's lines describe the pair as it was transpiled, and a `.by`
    /// saved since has other lines: the map would answer about it with total
    /// confidence and be wrong. a program `by run --in-place` runs takes this
    /// in its stride — its runner transpiles a module saved since again as it
    /// imports it, and one that does not check runs its last transpile, at the
    /// lines of its python, which is a location of this kind
    SourceChanged {
        /// the generated file
        file: PathBuf,
        /// the `.by` it was transpiled from
        source: PathBuf,
    },

    /// nothing was generated for that `.by` line or for any line after it
    ///
    /// the analogue of [`crate::Unbound::NoExecutableLine`] one level up: there
    /// is nowhere in the generated python for a location at the end of a `.by`
    /// file to go
    NoGeneratedLine {
        /// the `.by` file
        file: PathBuf,
        /// the line that was asked about
        requested: u32,
        /// the last `.by` line the transpiler generated anything for, if any
        last_mapped: Option<u32>,
    },
}

impl std::fmt::Display for Unmapped {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInTheMap { file } => write!(
                formatter,
                "the basedpython source map says nothing about `{}`. it covers \
                 the files this build transpiled and no others — if that file \
                 is part of the project, transpile again so the map takes it in",
                file.display()
            ),
            Self::PastTheEnd {
                file,
                line,
                covered,
            } => write!(
                formatter,
                "the source map covers {covered} lines of `{}` and line {line} \
                 is past the end of it. the file that was generated is not the \
                 file being read",
                file.display()
            ),
            Self::NoSourceLine { file, line, source } => write!(
                formatter,
                "line {line} of `{}` was emitted by the transpiler and no line \
                 of `{}` is behind it. bpd will not report a `.by` line it was \
                 not given one for",
                file.display(),
                source.display()
            ),
            Self::SourceChanged { file, source } => write!(
                formatter,
                "`{}` no longer holds what `{}` was transpiled from, so the \
                 source map's lines for it describe a file that is not there \
                 any more. bpd will not report a line of it",
                source.display(),
                file.display()
            ),
            Self::NoGeneratedLine {
                file,
                requested,
                last_mapped,
            } => {
                write!(
                    formatter,
                    "the transpiler generated nothing for line {requested} of \
                     `{}`, or for any line after it",
                    file.display()
                )?;
                match last_mapped {
                    Some(last) => write!(
                        formatter,
                        ". the last line it generated anything for is line {last}"
                    ),
                    None => formatter
                        .write_str(". it generated nothing for any line of that file at all"),
                }
            }
        }
    }
}

/// why a map could not be loaded, or could not be trusted once it was
///
/// none of these degrade into a map with a hole in it. a map that loaded with
/// something wrong about it is worse than no map, because everything downstream
/// was written to believe it
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum MapError {
    /// the build directory has no map file in it
    #[error(
        "`{}` holds no `{MAP_FILENAME}`. that file is written by `by run`, \
         beside the python it generated — a directory without one is not a \
         basedpython build directory",
        directory.display()
    )]
    NoMapFile {
        /// the directory that was looked in
        directory: PathBuf,
    },

    /// the map file could not be read
    #[error("could not read `{}`", path.display())]
    Unreadable {
        /// the file that could not be read
        path: PathBuf,
        /// what the filesystem said
        #[source]
        source: std::io::Error,
    },

    /// the map file is not the shape a map file is
    #[error("`{}` is not a source map: {source}", path.display())]
    Malformed {
        /// the map file
        path: PathBuf,
        /// what was wrong with it, and where
        #[source]
        source: ParseError,
    },

    /// the two tables do not describe the same set of files
    ///
    /// `SOURCEMAP` and `DIGESTS` are keyed identically by the emitter. an entry
    /// in one and not the other is a map that cannot be verified, and an
    /// unverified entry is not one this module will resolve a line from
    #[error(
        "`{}` maps `{}` and carries no digest for it, so nothing can say \
         whether that file is still the one it describes",
        path.display(),
        generated.display()
    )]
    UndigestedEntry {
        /// the map file
        path: PathBuf,
        /// the generated file with no digest beside it
        generated: PathBuf,
    },

    /// a digest names an algorithm this reader cannot recompute
    ///
    /// deliberately fatal rather than skipped. a reader that met an unknown
    /// algorithm and mapped the entry anyway would be trusting a map it had not
    /// checked, which is the one thing the digest exists to stop
    #[error(
        "the digest `{digest}` in `{}` names an algorithm bpd cannot \
         recompute. it understands `{ALGORITHM}:` — this build was written by a \
         newer `by` than this bpd knows about, so update bpd",
        path.display()
    )]
    UnknownDigest {
        /// the map file
        path: PathBuf,
        /// the digest as it was written
        digest: String,
    },

    /// one of the files the map describes could not be read to check it
    #[error("could not read `{}` to check it against the source map", path.display())]
    Uncheckable {
        /// the file that could not be read
        path: PathBuf,
        /// what the filesystem said
        #[source]
        source: std::io::Error,
    },

    /// a file the map describes is not the file it was built from
    ///
    /// the whole map is refused rather than the entry. a build with a stale file
    /// in it is a stale build, the fix is to transpile again, and a map that
    /// went on answering about the files that had not moved would be one a
    /// person could keep using without ever finding out
    #[error("{}", stale(directory, changed))]
    Stale {
        /// the build directory the map is in
        directory: PathBuf,
        /// every file that is no longer what the map describes
        changed: Vec<PathBuf>,
    },

    /// what `by retranspile` answered was handed over for a program that does
    /// not run in place
    ///
    /// a staged tree is given an edit by `by restage`, which writes the tree
    /// and the map beside it, and the map is read again from there
    #[error(
        "the program runs out of the tree in `{}`, which `by run` staged, and \
         what `by retranspile` answers is for a program `by run --in-place` \
         runs. stage the edit into the tree with `by restage`, and read the map \
         again",
        directory.display()
    )]
    NotInPlace {
        /// the build directory the map is in
        directory: PathBuf,
    },
}

/// what a `write!` into a `String` cannot do, said once rather than at each of
/// them
const GROWS: &str = "a `String` grows to fit and has no other way to fail";

/// [`MapError::Stale`], which is the message this whole module exists for
fn stale(directory: &Path, changed: &[PathBuf]) -> String {
    let mut message = format!(
        "the basedpython build in `{}` is stale: ",
        directory.display()
    );
    match changed {
        [one] => {
            write!(message, "`{}` has changed", one.display()).expect(GROWS);
        }
        many => {
            write!(message, "{} files have changed —", many.len()).expect(GROWS);
            for file in many {
                write!(message, " `{}`", file.display()).expect(GROWS);
            }
        }
    }
    message.push_str(
        " since it was transpiled. every line the map reports about it would be \
         wrong with total confidence, so bpd will not report one. transpile \
         again and debug the build that comes out",
    );
    message
}

impl SourceMap {
    /// read the map out of a build directory and check it against disk
    ///
    /// the only way to a map, with [`Self::again`] and [`Self::retranspiled`],
    /// which read it the same way. it parses [`MAP_FILENAME`], recomputes both
    /// digests of **every** entry from the files on disk, and refuses if any of
    /// them has moved — so a `SourceMap` in hand is a map that was true a
    /// moment ago. the one exception is a program `by run --in-place` runs,
    /// whose runner transpiles a module saved since again by itself: there a
    /// `.by` that moved is that module's stale transpile rather than a stale
    /// build, and the pair is kept to be checked again wherever a line is
    /// mapped through it
    ///
    /// the paths inside are canonicalised, because a location arrives spelled
    /// however the interpreter or the user spelled it. the map's own keys are
    /// what the transpiler wrote, which on macos is a `/var` path that `/tmp`
    /// symlinks to — the runner shim upstream calls `os.path.realpath` for the
    /// same reason
    pub fn load(directory: &Path) -> Result<Self, MapError> {
        Self::read(directory, BTreeMap::new(), &[])
    }

    /// the map, read again out of the directory it was read from
    ///
    /// what a reload goes back to: a staged tree's map is rewritten by
    /// `by restage`, and is read as it is now. a run's map in place is never
    /// rewritten, and what `by retranspile` answered since — which the map
    /// read now does not hold — is taken again, checked again against disk
    ///
    /// # errors
    ///
    /// every way [`Self::load`] refuses
    pub fn again(&self) -> Result<Self, MapError> {
        Self::read(&self.directory, self.retranspiled.clone(), &[])
    }

    /// the map with what `by retranspile` answered for each of `answers` in
    /// place of the entry each `.by` had
    ///
    /// each answer is checked as an entry of the map is — both digests against
    /// disk, and its tables by the map's own grammar. an answer for a `.by`
    /// that has moved on since it was transpiled is refused as stale, because
    /// it was handed over to be compiled now. a later answer for a `.by`
    /// replaces an earlier one, and an answer for a `.by` the map has no entry
    /// for — one added since the run started, which the program imports as
    /// any of its modules — is an entry of its own
    ///
    /// # errors
    ///
    /// [`MapError::NotInPlace`] for a map of a staged tree, and every way an
    /// answer can fail its check, as [`MapError`] names it
    pub fn retranspiled(&self, answers: &[Retranspiled]) -> Result<Self, MapError> {
        if !self.in_place {
            return Err(MapError::NotInPlace {
                directory: self.directory.clone(),
            });
        }
        Self::read(&self.directory, self.retranspiled.clone(), answers)
    }

    /// read the map out of `directory`, with the answers `by retranspile` gave
    /// earlier in `taken` and the ones just handed over in `fresh` in place of
    /// the entries their `.by` had
    fn read(
        directory: &Path,
        mut taken: BTreeMap<PathBuf, Retranspiled>,
        fresh: &[Retranspiled],
    ) -> Result<Self, MapError> {
        let path = directory.join(MAP_FILENAME);
        if !path.is_file() {
            return Err(MapError::NoMapFile {
                directory: directory.to_path_buf(),
            });
        }
        let text = std::fs::read_to_string(&path).map_err(|source| MapError::Unreadable {
            path: path.clone(),
            source,
        })?;
        let (tables, own) = literal::read(&text).map_err(|source| MapError::Malformed {
            path: path.clone(),
            source,
        })?;
        // canonical, because the map spells a path the way `by` was handed its
        // temporary directory — `/var/folders/…` on macos — and the interpreter
        // names the same file `/private/var/folders/…`. a file the map names
        // that is not there is the map describing a tree that is not this one,
        // which is refused like a digest that does not match
        let launcher = own.launcher.as_deref().map(canonical).transpose()?;
        let by_code = own
            .by_code
            .iter()
            .map(|file| canonical(file))
            .collect::<Result<Vec<_>, _>>()?;
        let (carried, in_place) = project_in(directory)?;
        let answered = !(taken.is_empty() && fresh.is_empty());
        if answered && !in_place {
            return Err(MapError::NotInPlace {
                directory: directory.to_path_buf(),
            });
        }

        let mut pairs = BTreeMap::new();
        let mut changed = Vec::new();
        for entry in tables {
            let Some(pair) = checked(&path, entry, &mut changed, in_place)? else {
                continue;
            };
            pairs.insert(pair.generated.clone(), pair);
        }

        // what `by retranspile` answered takes the place of the entry its `.by`
        // has. one taken earlier is the program's transpile of that module as
        // much as an entry of the map is, and is held to the same rule; one
        // handed over now was handed over to be compiled now, and a `.by` that
        // has moved on since is a stale answer rather than a module's last
        // transpile
        for answer in fresh {
            taken.insert(canonical(&answer.by_path)?, answer.clone());
        }
        //
        // a `.by` the map has no entry for is one added since the run started,
        // which the runner transpiles as the program first imports it, and its
        // answer is an entry of its own
        for (source, answer) in &taken {
            let replaced = pairs
                .iter()
                .find(|(_, pair)| pair.source == *source)
                .map(|(generated, _)| generated.clone());
            let entry = literal::retranspiled(
                answer.key.clone(),
                answer.by_path.clone(),
                &answer.lines,
                &answer.columns,
                literal::Digests {
                    source: answer.digests.by.clone(),
                    generated: answer.digests.py.clone(),
                },
            )
            .map_err(|source| MapError::Malformed {
                path: answer.key.clone(),
                source,
            })?;
            let just_handed_over = fresh.iter().any(|one| one == answer);
            let Some(pair) = checked(&answer.key, entry, &mut changed, !just_handed_over)? else {
                continue;
            };
            if let Some(replaced) = replaced {
                pairs.remove(&replaced);
            }
            pairs.insert(pair.generated.clone(), pair);
        }

        if !changed.is_empty() {
            return Err(MapError::Stale {
                directory: directory.to_path_buf(),
                changed,
            });
        }

        Ok(Self {
            directory: directory.to_path_buf(),
            pairs,
            launcher,
            by_code,
            carried,
            in_place,
            retranspiled: taken,
        })
    }

    /// whether the program runs in place, `by run --in-place`, rather than out
    /// of a tree `by run` staged it into
    #[must_use]
    pub const fn is_in_place(&self) -> bool {
        self.in_place
    }

    /// the build directory this map was read out of
    ///
    /// what a reload goes back to. the map and the directory are one fact — a
    /// map read from somewhere else would describe a different build — so the
    /// directory travels with it rather than being remembered beside it
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// the pair a `.by` is the source of
    ///
    /// the direction a **file** goes rather than a location: a client naming a
    /// `.by` in a request about code is naming a file the interpreter never
    /// compiled, and this is what says which generated python it did. the digest
    /// comes with it, because the question that follows is always whether the
    /// `.by` on disk is still the one that was transpiled
    ///
    /// # errors
    ///
    /// [`Unmapped::NotInTheMap`] when no pair of this build was transpiled from
    /// that file
    pub fn generated_from(&self, source: &Path) -> Result<&MappedFile, Unmapped> {
        self.pair_from(source).ok_or_else(|| Unmapped::NotInTheMap {
            file: source.to_path_buf(),
        })
    }

    /// the `.by` location a generated python location came from
    ///
    /// the direction a frame, a stop and a traceback go. every failure is an
    /// [`Unmapped`] naming the file, and none of them is a line
    pub fn to_source(&self, generated: &Path, line: u32) -> Result<Located, Unmapped> {
        let Some(pair) = self.pair_generating(generated) else {
            return Err(Unmapped::NotInTheMap {
                file: generated.to_path_buf(),
            });
        };
        Ok(Located {
            file: pair.source.clone(),
            line: pair.to_source(line)?,
        })
    }

    /// the generated python location a `.by` location becomes
    ///
    /// the direction a breakpoint goes. the rule is [`MappedFile::to_generated`]
    pub fn to_generated(&self, source: &Path, line: u32) -> Result<Located, Unmapped> {
        let Some(pair) = self.pair_from(source) else {
            return Err(Unmapped::NotInTheMap {
                file: source.to_path_buf(),
            });
        };
        Ok(Located {
            file: pair.generated.clone(),
            line: pair.to_generated(line)?,
        })
    }

    /// the pairs this map holds, for the debuggee that applies them
    ///
    /// **what crosses to the agent.** the agent is handed the tables and never
    /// the decision: this value only exists because [`SourceMap::load`] already
    /// hashed both files of every pair against disk, and there is no other way
    /// to have one. a debuggee that verified its own map would be the thing
    /// being measured vouching for the instrument
    #[must_use]
    pub fn files(&self) -> Vec<MappedFile> {
        self.pairs.values().cloned().collect()
    }

    /// whether `program` is the runner this build names as its launcher
    ///
    /// compared canonically: the map writes the runner's path the way `by`
    /// spelled its temporary directory, and a client hands bpd the path the way
    /// the runner was started with it. a map from a `by` that names no launcher
    /// answers `false` for everything
    #[must_use]
    pub fn is_launcher(&self, program: &Path) -> bool {
        self.launcher.as_ref().is_some_and(|launcher| {
            crate::path::resolved(program).is_ok_and(|program| &program == launcher)
        })
    }

    /// every file of `by`'s own python in the tree, canonical — the runner, the
    /// runtime's helpers, its plugins and the map. none of it is the program's
    #[must_use]
    pub fn by_code(&self) -> &[PathBuf] {
        &self.by_code
    }

    /// the project file a hand-written `.py` copied into the tree stands for
    ///
    /// `by run` copies every `.py` of the project into the tree, and its runner
    /// compiles each copy under the **project** path, so tracebacks and
    /// breakpoints name the file the user edits. that makes the copy a path no
    /// code object in the process is named after: a request naming the copy is
    /// about the project file. `None` for anything that is not a carried copy
    #[must_use]
    pub fn carried_from(&self, staged: &Path) -> Option<&Path> {
        let staged = crate::path::resolved(staged).ok()?;
        self.carried.get(&staged).map(PathBuf::as_path)
    }

    /// the pair whose generated python is that file
    fn pair_generating(&self, file: &Path) -> Option<&MappedFile> {
        let file = crate::path::resolved(file).ok()?;
        self.pairs.get(&file)
    }

    /// the pair whose `.by` source is that file
    fn pair_from(&self, file: &Path) -> Option<&MappedFile> {
        let file = crate::path::resolved(file).ok()?;
        self.pairs.values().find(|pair| pair.source == file)
    }
}

/// one entry, its digests recomputed from the files on disk
///
/// every file that is not what its digest says goes in `changed`, which the
/// caller refuses the whole map for — save the one case `source_may_move`
/// allows. in a program `by run --in-place` runs, a `.by` saved since it was
/// transpiled is that module's stale transpile and not a stale build: the
/// runner transpiles it again as the program imports it, and runs the old one,
/// at the lines of its python, when it does not check. so the pair is kept, and
/// whatever maps a line through it reads the `.by` again at that moment — see
/// [`MappedFile::source_unchanged`]. the generated python is never allowed to
/// move: a transpile in the run cache is named by its own bytes, and one that
/// does not hold them is damaged
fn checked(
    path: &Path,
    entry: literal::Entry,
    changed: &mut Vec<PathBuf>,
    source_may_move: bool,
) -> Result<Option<MappedFile>, MapError> {
    let Some(digests) = entry.digests else {
        return Err(MapError::UndigestedEntry {
            path: path.to_path_buf(),
            generated: entry.generated,
        });
    };
    let mut moved = false;
    for (file, digest, may_move) in [
        (&entry.generated, &digests.generated, false),
        (&entry.source, &digests.source, source_may_move),
    ] {
        let Some(hex) = digest
            .strip_prefix(ALGORITHM)
            .and_then(|rest| rest.strip_prefix(':'))
        else {
            return Err(MapError::UnknownDigest {
                path: path.to_path_buf(),
                digest: digest.clone(),
            });
        };
        let same = match std::fs::read(file) {
            Ok(bytes) => digest_of(&bytes) == hex,
            // a `.by` deleted since a program run in place transpiled it is the
            // one case a file need not be readable: the module runs its last
            // transpile, and nothing maps a line of it
            Err(_) if may_move => false,
            Err(source) => {
                return Err(MapError::Uncheckable {
                    path: file.clone(),
                    source,
                });
            }
        };
        if !same && !may_move {
            changed.push(file.clone());
            moved = true;
        }
    }
    if moved {
        return Ok(None);
    }

    // canonicalising after the read, so a file that is not there is reported
    // as unreadable rather than as an unresolvable path. a `.by` deleted from
    // under a program run in place keeps the path the map spells it with
    let generated = canonical(&entry.generated)?;
    let source = crate::path::resolved(&entry.source).or_else(|error| {
        if source_may_move {
            Ok(entry.source.clone())
        } else {
            Err(MapError::Uncheckable {
                path: entry.source.clone(),
                source: error,
            })
        }
    })?;
    Ok(Some(MappedFile {
        generated,
        source,
        digest: digests.source,
        lines: entry.lines,
        columns: entry.columns,
    }))
}

/// the digest of some bytes, in the form [`MAP_FILENAME`] writes one
///
/// public because the agent recomputes it: `bpd` checked the `.by` at launch,
/// and the debuggee is the only thing that can check it **again** at the moment
/// a user asks to see it. the algorithm is named in the value for the reason it
/// is named in the file — a reader that met one it could not recompute and
/// compared the hex anyway would be comparing something it never produced
#[must_use]
pub fn digest(bytes: &[u8]) -> String {
    format!("{ALGORITHM}:{}", digest_of(bytes))
}

/// what [`PROJECT_FILENAME`] says about how the program runs: what was carried
/// into the tree, keyed by the canonical path of each copy, and whether it runs
/// in place
///
/// a tree with no project file, or one that names no `CARRIED`, carried
/// nothing. a copy the tree no longer holds is left out rather than refused:
/// nothing in the process can be named after it, so there is nothing for it to
/// translate
fn project_in(directory: &Path) -> Result<(BTreeMap<PathBuf, PathBuf>, bool), MapError> {
    let path = directory.join(PROJECT_FILENAME);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok((BTreeMap::new(), false));
        }
        Err(source) => return Err(MapError::Unreadable { path, source }),
    };
    let project = literal::project(&text).map_err(|source| MapError::Malformed {
        path: path.clone(),
        source,
    })?;
    let carried = project
        .carried
        .into_iter()
        .filter_map(|(staged, source)| {
            let staged = crate::path::resolved(&directory.join(staged)).ok()?;
            let source = crate::path::resolved(&source).unwrap_or(source);
            Some((staged, source))
        })
        .collect();
    Ok((carried, project.in_place))
}

/// a path as the filesystem really spells it, in the form an interpreter
/// reports one — see [`crate::path`]
fn canonical(path: &Path) -> Result<PathBuf, MapError> {
    crate::path::resolved(path).map_err(|source| MapError::Uncheckable {
        path: path.to_path_buf(),
        source,
    })
}

/// the sha-256 of some bytes, as lowercase hex
fn digest_of(bytes: &[u8]) -> String {
    use sha2::Digest as _;

    let mut out = String::with_capacity(64);
    for byte in sha2::Sha256::digest(bytes) {
        write!(out, "{byte:02x}").expect(GROWS);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// a build directory holding a `.by`, the python it "generated" and a map
    ///
    /// the pair does not have to have come out of the transpiler for the map to
    /// be a valid one — a map is a claim about two files and a table, and this
    /// makes one whose digests are true. what it buys is a table this test can
    /// choose, so the cases that matter (a prelude with no source, a `.by` line
    /// nothing was generated for) are reachable without finding a `.by` program
    /// that happens to produce them
    struct Build {
        directory: tempfile::TempDir,
        source: PathBuf,
        generated: PathBuf,
    }

    /// a path as a map carries one — see the escapes this module parses
    fn in_a_map(path: &Path) -> String {
        path.display()
            .to_string()
            .replace('\\', r"\\")
            .replace('"', "\\\"")
    }

    impl Build {
        fn new(by: &str, py: &str, lines: &[Option<u32>]) -> Self {
            let directory = tempfile::tempdir().expect("a temporary directory");
            let source = directory.path().join("demo.by");
            let generated = directory.path().join("demo.py");
            std::fs::write(&source, by).expect("the .by is written");
            std::fs::write(&generated, py).expect("the .py is written");
            let build = Self {
                directory,
                source,
                generated,
            };
            build.write_map(lines, None, None);
            build
        }

        /// write the map, optionally lying about one of the two digests
        fn write_map(&self, lines: &[Option<u32>], by: Option<&str>, py: Option<&str>) {
            let table: Vec<String> = lines
                .iter()
                .map(|line| line.map_or_else(|| "-".to_owned(), |line| line.to_string()))
                .collect();
            let by = by.map_or_else(
                || format!("{ALGORITHM}:{}", digest_of(&read(&self.source))),
                ToOwned::to_owned,
            );
            let py = py.map_or_else(
                || format!("{ALGORITHM}:{}", digest_of(&read(&self.generated))),
                ToOwned::to_owned,
            );
            // escaped, because a map's strings take `\\` and `\"` and **a
            // windows path is full of the first**: written raw, `C:\Users\…`
            // reaches the parser as `\U` and is refused by name — which is this
            // module's own parser doing its job about a map its own tests wrote
            // badly
            let generated = in_a_map(&self.generated);
            let source = in_a_map(&self.source);
            std::fs::write(
                self.directory.path().join(MAP_FILENAME),
                format!(
                    "# generated by `by run`\n\
                     SOURCEMAP = {{\n    \"{generated}\": (\"{source}\", \"{}\"),\n}}\n\n\
                     DIGESTS = {{\n    \"{generated}\": {{\"by\": \"{by}\", \"py\": \"{py}\"}},\n}}\n\n\
                     COLUMNS = {{}}\n",
                    table.join(",")
                ),
            )
            .expect("the map is written");
        }

        fn load(&self) -> Result<SourceMap, MapError> {
            SourceMap::load(self.directory.path())
        }

        fn loaded(&self) -> SourceMap {
            self.load().expect("the map this test wrote loads")
        }
    }

    fn read(path: &Path) -> Vec<u8> {
        std::fs::read(path).expect("a file this test just wrote")
    }

    /// a three-line prelude and then five `.by` lines, one of which became two
    fn ordinary() -> Build {
        Build::new(
            "a\nb\nc\nd\ne\n",
            "import x\nimport y\nimport z\nA\nB\nB2\nC\nD\n",
            &[
                None,
                None,
                None,
                Some(0),
                Some(1),
                Some(1),
                Some(2),
                Some(3),
            ],
        )
    }

    #[test]
    fn a_generated_line_resolves_to_the_by_line_it_came_from() {
        let build = ordinary();
        let map = build.loaded();

        let located = map
            .to_source(&build.generated, 4)
            .expect("generated line 4 came from the first `.by` line");
        assert_eq!(located.line, 1);
        assert_eq!(
            located.file,
            crate::path::resolved(&build.source).expect("on disk")
        );
    }

    #[test]
    fn a_pair_whose_by_was_saved_since_the_map_was_read_says_so() {
        let build = ordinary();
        let map = build.loaded();
        let pair = map
            .generated_from(&build.source)
            .expect("the entry maps the source");
        assert_eq!(pair.source_unchanged(), Ok(()));

        std::fs::write(&build.source, "a\nb\n").expect("the user saves");
        let changed = pair
            .source_unchanged()
            .expect_err("the `.by` holds something else now");
        assert!(
            matches!(&changed, Unmapped::SourceChanged { source, .. } if *source == pair.source),
            "{changed:?}"
        );

        std::fs::remove_file(&build.source).expect("the user deletes it");
        assert!(matches!(
            pair.source_unchanged(),
            Err(Unmapped::SourceChanged { .. })
        ));
    }

    #[test]
    fn a_generated_line_the_transpiler_invented_is_refused_rather_than_attributed() {
        // the whole rule in one test. lines 1 to 3 are prelude, and the nearest
        // `.by` line to them is line 1 — which is exactly the answer a fallback
        // would give and exactly the answer that would be a lie
        let build = ordinary();
        let map = build.loaded();

        for line in 1..=3 {
            let refusal = map
                .to_source(&build.generated, line)
                .expect_err("a prelude line has no `.by` behind it");
            assert!(
                matches!(refusal, Unmapped::NoSourceLine { .. }),
                "expected no source line for generated line {line}, got {refusal:?}"
            );
            let said = refusal.to_string();
            assert!(
                said.contains("demo.py"),
                "the refusal names the file: {said}"
            );
        }
    }

    #[test]
    fn a_line_past_the_end_of_what_the_map_covers_is_refused() {
        let build = ordinary();
        let map = build.loaded();

        let refusal = map
            .to_source(&build.generated, 9)
            .expect_err("the map covers eight lines");
        assert!(matches!(
            refusal,
            Unmapped::PastTheEnd {
                covered: 8,
                line: 9,
                ..
            }
        ));
    }

    #[test]
    fn a_by_line_resolves_to_the_first_generated_line_it_became() {
        let build = ordinary();
        let map = build.loaded();

        // `.by` line 2 became generated lines 5 and 6. a stop on the second
        // would land in the middle of the statement the first one starts
        let located = map
            .to_generated(&build.source, 2)
            .expect("the second `.by` line was generated");
        assert_eq!(located.line, 5);
        assert_eq!(
            located.file,
            crate::path::resolved(&build.generated).expect("on disk")
        );
    }

    #[test]
    fn a_by_line_nothing_was_generated_for_moves_to_the_next_one_that_was() {
        // a blank line and a comment generate nothing, and a breakpoint on one
        // moves forward exactly as it does in ordinary python. what makes that
        // honest is that the caller maps the answer back and says where it went
        let build = Build::new("a\n\n\nb\n", "A\nB\n", &[Some(0), Some(3)]);
        let map = build.loaded();

        let located = map
            .to_generated(&build.source, 2)
            .expect("line 4 is the next `.by` line anything was generated for");
        assert_eq!(located.line, 2);
        assert_eq!(map.to_source(&located.file, 2).expect("and back").line, 4);
    }

    #[test]
    fn a_by_line_past_everything_the_transpiler_generated_is_refused() {
        let build = ordinary();
        let map = build.loaded();

        let refusal = map
            .to_generated(&build.source, 5)
            .expect_err("nothing was generated for the fifth `.by` line");
        let Unmapped::NoGeneratedLine { last_mapped, .. } = &refusal else {
            panic!("expected no generated line, got {refusal:?}")
        };
        assert_eq!(*last_mapped, Some(4));
        assert!(refusal.to_string().contains("line 4"), "{refusal}");
    }

    #[test]
    fn a_file_the_map_says_nothing_about_is_refused_rather_than_passed_through() {
        let build = ordinary();
        let map = build.loaded();
        let stranger = build.directory.path().join("other.py");
        std::fs::write(&stranger, "x = 1\n").expect("a file to ask about");

        assert!(matches!(
            map.to_source(&stranger, 1),
            Err(Unmapped::NotInTheMap { .. })
        ));
        assert!(matches!(
            map.to_generated(&stranger, 1),
            Err(Unmapped::NotInTheMap { .. })
        ));
    }

    #[test]
    fn a_by_edited_since_the_transpile_refuses_the_whole_map() {
        let build = ordinary();
        std::fs::write(&build.source, "a\nb\nc\nd\ne\nf\n").expect("the user edits their file");

        let error = build.load().expect_err("the map no longer describes it");
        let MapError::Stale { changed, .. } = &error else {
            panic!("expected a stale map, got {error:?}")
        };
        assert_eq!(changed, std::slice::from_ref(&build.source));
        let said = error.to_string();
        assert!(said.contains("demo.by"), "{said}");
        assert!(said.contains("transpile again"), "{said}");
    }

    /// mark the build a run `by run --in-place` made, as its project file does
    fn run_in_place(build: &Build) {
        std::fs::write(
            build.directory.path().join(PROJECT_FILENAME),
            "ROOT = \"/p\"\nCARRIED = {}\nIN_PLACE = True\n",
        )
        .expect("the project file is written");
    }

    /// what `by retranspile` answers for the build's `.by`, as it is on disk
    /// now, transpiled to `python` with `lines`
    fn answer(build: &Build, python: &str, lines: &str) -> Retranspiled {
        let key = build.directory.path().join("retranspiled.py");
        std::fs::write(&key, python).expect("the transpile is written");
        Retranspiled {
            source: build.source.clone(),
            key: key.clone(),
            by_path: build.source.clone(),
            lines: lines.to_owned(),
            columns: String::new(),
            digests: RetranspiledDigests {
                by: digest(&read(&build.source)),
                py: digest(&read(&key)),
            },
            packages: Vec::new(),
        }
    }

    #[test]
    fn a_by_saved_since_a_run_in_place_transpiled_it_is_that_modules_stale_transpile() {
        // the runner of a program run in place transpiles a module whose `.by`
        // was saved again as it imports it, so a saved `.by` is one module's
        // stale transpile rather than a stale build. the pair is kept, and says
        // it is stale wherever a line is mapped through it
        let build = ordinary();
        run_in_place(&build);
        std::fs::write(&build.source, "x\na\nb\nc\nd\ne\n").expect("the user saves");

        let map = build
            .load()
            .expect("in place, a saved `.by` is not a stale build");
        assert!(map.is_in_place());
        let pair = map.generated_from(&build.source).expect("the pair is kept");
        assert!(matches!(
            pair.source_unchanged(),
            Err(Unmapped::SourceChanged { .. })
        ));

        // the transpile itself is named by its own bytes, and one that does not
        // hold them is damaged, in place as anywhere
        std::fs::write(&build.generated, "damaged\n").expect("the transpile is overwritten");
        assert!(matches!(build.load(), Err(MapError::Stale { .. })));
    }

    #[test]
    fn what_by_retranspile_answered_takes_the_place_of_the_entry_its_by_had() {
        let build = ordinary();
        run_in_place(&build);
        let map = build.loaded();
        // the user puts a line at the top of the `.by`, and `by retranspile`
        // transpiles it with no prelude at all
        std::fs::write(&build.source, "new\na\nb\nc\nd\ne\n").expect("the user saves");
        let answered = answer(&build, "N\nA\nB\nC\nD\nE\n", "0,1,2,3,4,5");

        let map = map
            .retranspiled(std::slice::from_ref(&answered))
            .expect("the answer is checked and taken");
        let pair = map
            .generated_from(&build.source)
            .expect("the `.by` has one entry");
        assert_eq!(
            pair.generated,
            crate::path::resolved(&answered.key).expect("on disk")
        );
        assert_eq!(pair.source_unchanged(), Ok(()));
        assert_eq!(
            map.to_source(&answered.key, 2).expect("mapped").line,
            2,
            "the new table, not the old one's three lines of prelude"
        );
        assert_eq!(map.files().len(), 1, "it took the old entry's place");

        // read again, the map keeps it: the map on disk never holds it
        let again = map.again().expect("the map reads again");
        assert_eq!(again, map);
    }

    #[test]
    fn an_answer_for_a_by_that_moved_on_since_is_refused_as_stale() {
        let build = ordinary();
        run_in_place(&build);
        let map = build.loaded();
        std::fs::write(&build.source, "new\na\nb\nc\nd\ne\n").expect("the user saves");
        let answered = answer(&build, "N\nA\nB\nC\nD\nE\n", "0,1,2,3,4,5");
        std::fs::write(&build.source, "newer\n").expect("and saves again");

        let refused = map
            .retranspiled(&[answered])
            .expect_err("the answer is about a `.by` that is not there any more");
        let MapError::Stale { changed, .. } = &refused else {
            panic!("{refused:?}")
        };
        assert_eq!(changed, &[build.source]);
    }

    #[test]
    fn an_answer_is_refused_for_a_staged_tree() {
        let build = ordinary();
        let staged = build.loaded();
        let answered = answer(&build, "A\nB\nC\nD\nE\n", "0,1,2,3,4");
        assert!(matches!(
            staged.retranspiled(&[answered]),
            Err(MapError::NotInPlace { .. })
        ));
    }

    #[test]
    fn an_answer_for_a_by_added_since_the_run_started_is_an_entry_of_its_own() {
        // the runner of a program run in place imports a `.by` added while it
        // runs, transpiled by `by retranspile` as the rest were, so a `.by` the
        // map has no entry for is one of the program's modules all the same
        let build = ordinary();
        run_in_place(&build);
        let map = build.loaded();
        let added = build.directory.path().join("added.by");
        std::fs::write(&added, "x\ny\n").expect("the user adds a module");
        let key = build.directory.path().join("added.py");
        std::fs::write(&key, "X\nY\n").expect("its transpile is written");
        let answered = Retranspiled {
            source: added.clone(),
            key: key.clone(),
            by_path: added.clone(),
            lines: "0,1".to_owned(),
            columns: String::new(),
            digests: RetranspiledDigests {
                by: digest(&read(&added)),
                py: digest(&read(&key)),
            },
            packages: Vec::new(),
        };

        let map = map.retranspiled(&[answered]).expect("the answer is taken");
        assert_eq!(map.files().len(), 2, "the run's module and the one added");
        assert_eq!(
            map.to_source(&key, 2).expect("mapped").file,
            crate::path::resolved(&added).expect("on disk")
        );
        assert!(map.generated_from(&build.source).is_ok());
    }

    /// what `by retranspile` printed for one module, as `by` d44d1a86 prints it,
    /// with `packages` as given
    fn printed(packages: &str) -> String {
        format!(
            "{{\"source\":\"app/swap.by\",\"key\":\"/c/runs/r/retranspiled/f7/fb.py\",\
             \"byPath\":\"/p/app/swap.by\",\"lines\":\"0,1,2\",\
             \"columns\":\"0 19 0 0;0 9 1 0;0 12 2 0;\",\
             \"digests\":{{\"by\":\"sha256:4f\",\"py\":\"sha256:4f\"}},\
             \"packages\":{packages}}}"
        )
    }

    #[test]
    fn an_answer_is_read_as_by_retranspile_prints_it_with_and_without_packages() {
        let without: Retranspiled =
            serde_json::from_str(&printed("[]")).expect("an answer of a module in no package");
        assert!(without.packages.is_empty());
        let with: Retranspiled = serde_json::from_str(&printed("[\"/p/app\"]"))
            .expect("an answer of a module in a package without an initializer");
        assert_eq!(with.packages, [PathBuf::from("/p/app")]);

        // a field `by` does not print, or one it no longer leaves out, is
        // refused by name rather than read past: the contract is checked
        // exactly, both ways
        let older = printed("[]").replace(",\"packages\":[]", "");
        let refused = serde_json::from_str::<Retranspiled>(&older)
            .expect_err("an answer without `packages` is from an older `by`");
        assert!(refused.to_string().contains("packages"), "{refused}");
        let answer = printed("[]");
        let newer = format!(
            "{},\"later\":1}}",
            answer
                .strip_suffix('}')
                .expect("an answer is one json object")
        );
        let refused = serde_json::from_str::<Retranspiled>(&newer)
            .expect_err("a field this bpd does not know is refused");
        assert!(refused.to_string().contains("later"), "{refused}");

        // what `by retranspile` bc964b2f answers about anything but a module it
        // transpiled — a directory, or a `.py` added since the run started — is
        // not a transpile, and nothing compiles out of it: it is refused naming
        // what it holds
        for (answer, holds) in [
            (
                "{\"source\":\"app\",\"package\":true,\"tree\":\"src/app\"}",
                "package",
            ),
            ("{\"source\":\"app/new.py\",\"laidOut\":true}", "laidOut"),
        ] {
            let refused = serde_json::from_str::<Retranspiled>(answer)
                .expect_err("an answer that is not a transpile is refused");
            assert!(refused.to_string().contains(holds), "{refused}");
        }
    }

    #[test]
    fn a_generated_python_that_is_not_what_was_written_refuses_the_whole_map() {
        let build = ordinary();
        std::fs::write(&build.generated, "print('something else')\n").expect("a stale build");

        let error = build.load().expect_err("the generated python moved");
        assert!(matches!(error, MapError::Stale { .. }), "{error:?}");
    }

    #[test]
    fn both_files_moving_are_both_named() {
        let build = ordinary();
        std::fs::write(&build.source, "changed\n").expect("an edit");
        std::fs::write(&build.generated, "changed\n").expect("another");

        let error = build.load().expect_err("both moved");
        let MapError::Stale { changed, .. } = &error else {
            panic!("expected a stale map, got {error:?}")
        };
        assert_eq!(changed.len(), 2, "{changed:?}");
        let said = error.to_string();
        assert!(said.contains("2 files have changed"), "{said}");
    }

    #[test]
    fn a_digest_algorithm_this_reader_cannot_recompute_is_refused_not_skipped() {
        let build = ordinary();
        build.write_map(
            &[
                None,
                None,
                None,
                Some(0),
                Some(1),
                Some(1),
                Some(2),
                Some(3),
            ],
            Some("blake3:00"),
            None,
        );

        let error = build.load().expect_err("bpd cannot recompute blake3");
        let MapError::UnknownDigest { digest, .. } = &error else {
            panic!("expected an unknown digest, got {error:?}")
        };
        assert_eq!(digest, "blake3:00");
        assert!(error.to_string().contains("update bpd"), "{error}");
    }

    #[test]
    fn a_directory_with_no_map_in_it_says_what_writes_one() {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let error = SourceMap::load(directory.path()).expect_err("there is no map");
        let said = error.to_string();
        assert!(said.contains("by run"), "{said}");
        assert!(said.contains(MAP_FILENAME), "{said}");
    }

    #[test]
    fn an_entry_with_no_digest_beside_it_is_refused() {
        let build = ordinary();
        let generated = in_a_map(&build.generated);
        let source = in_a_map(&build.source);
        std::fs::write(
            build.directory.path().join(MAP_FILENAME),
            format!(
                "SOURCEMAP = {{\n    \"{generated}\": (\"{source}\", \"-\"),\n}}\n\
                 DIGESTS = {{}}\nCOLUMNS = {{}}\n"
            ),
        )
        .expect("a map with nothing to check it by");

        let error = build.load().expect_err("nothing can verify that entry");
        assert!(
            matches!(error, MapError::UndigestedEntry { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn a_map_a_by_before_422bbe56_wrote_is_refused_naming_the_by() {
        // the map `by run` wrote before 422bbe56, captured, with its paths and
        // digests rewritten to files this test makes. it is true of those files
        // and is still refused: this bpd reads the packed tables a newer `by`
        // writes, and says so rather than reading a list as some other table
        const OLDER: &str = "\
# generated by `by run` — maps transpiled python frames to .by source
SOURCEMAP = {
    \"<gen>\": (\"<src>\", [None, None, None, None, None, None, None, None, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13]),
}

# sha-256 of the two files each SOURCEMAP entry describes, over the bytes
# the transpiler read and wrote. recompute both from disk before trusting a
# mapped line: a mismatch means the file is no longer the one mapped
DIGESTS = {
    \"<gen>\": {\"by\": \"<byd>\", \"py\": \"<pyd>\"},
}
";
        let build = ordinary();
        std::fs::write(
            build.directory.path().join(MAP_FILENAME),
            OLDER
                .replace("<gen>", &in_a_map(&build.generated))
                .replace("<src>", &in_a_map(&build.source))
                .replace(
                    "<byd>",
                    &format!("{ALGORITHM}:{}", digest_of(&read(&build.source))),
                )
                .replace(
                    "<pyd>",
                    &format!("{ALGORITHM}:{}", digest_of(&read(&build.generated))),
                ),
        )
        .expect("the captured map is written");

        let error = build.load().expect_err("a map in lists is refused");
        assert!(
            matches!(
                &error,
                MapError::Malformed {
                    source: ParseError::OlderBy {
                        name: "SOURCEMAP",
                        ..
                    },
                    ..
                }
            ),
            "{error:?}"
        );
        let said = error.to_string();
        assert!(said.contains("422bbe56"), "{said}");
    }

    /// pinned against output captured from `by run` bb1fdd2a, which packs a
    /// map as 422bbe56 first did. one entry of it, with the paths rewritten to
    /// files this test makes and the digests to theirs, because the ones in a
    /// real map are in a temporary directory that has been deleted
    const PACKED_REAL: &str = "\
# generated by basedpython — maps transpiled python frames to .by source
# the tables share their keys: the generated path, spelled as it is here
# each entry is (.by path, line table). the line table is one string: the zero-based
# .by line of each generated line, or `-` for one the transpiler wrote, joined by `,`
SOURCEMAP = {
    \"<gen>\": (\"<src>\", \"-,-,-,-,-,0,1,2,3,4,5,6\"),
}

# sha-256 of the two files each SOURCEMAP entry describes, over the bytes
# the transpiler read and wrote. recompute both from disk before trusting a
# mapped line: a mismatch means the file is no longer the one mapped
DIGESTS = {
    \"<gen>\": {\"by\": \"<byd>\", \"py\": \"<pyd>\"},
}

# for each generated line, the runs of its byte columns that are text the .by
# spells, as one string: each line's runs joined by `,` and ended by `;`. a run is
# `start end by_line by_column`, zero-based, or `start end` for a qualifier written
# in front of the author's name. every other column is the transpiler's
COLUMNS = {
    \"<gen>\": \";;;;;;0 10 1 0;;;0 8 4 0,11 42 4 15;0 7 5 0,7 16,16 37 5 7,53 59 5 28,65 67 5 34;17 46 6 0,63 75 6 29,81 82 6 41;\",
}

# the script a program in this tree is started through, which runs its entry
# module as `__main__`: none of its frames is the program's. None for a tree no
# program is started from
LAUNCHER = \"<dir>/_by_runner.py\"

# every file of by's own python in this tree, none of which is the program's code:
# the launcher, the runtime's helpers, this map
BY_CODE = [
    \"<dir>/_by_coverage_plugin.py\",
    \"<dir>/_by_project.py\",
    \"<dir>/_by_pytest.py\",
    \"<dir>/_by_repl.py\",
    \"<dir>/_by_runner.py\",
    \"<dir>/_by_runtime.py\",
    \"<dir>/_by_sourcemap.py\",
]

# the build of by that wrote this map, as _by_build.json names it
BY_BUILD = \"d89d1bb652419dbf\"
";

    #[test]
    fn the_packed_map_a_real_by_run_writes_is_the_shape_this_reads() {
        let build = Build::new(
            "a\nb\nc\nd\ne\nf\ng\n",
            "1\n2\n3\n4\n5\nA\nB\nC\nD\nE\nF\nG\n",
            &[],
        );
        let directory = build.directory.path();
        for own in [
            "_by_coverage_plugin.py",
            "_by_project.py",
            "_by_pytest.py",
            "_by_repl.py",
            "_by_runner.py",
            "_by_runtime.py",
        ] {
            std::fs::write(directory.join(own), "").expect("by's own file is written");
        }
        std::fs::write(
            directory.join(MAP_FILENAME),
            PACKED_REAL
                .replace("<gen>", &in_a_map(&build.generated))
                .replace("<src>", &in_a_map(&build.source))
                .replace("<dir>/", &in_a_map(&directory.join("")))
                .replace(
                    "<byd>",
                    &format!("{ALGORITHM}:{}", digest_of(&read(&build.source))),
                )
                .replace(
                    "<pyd>",
                    &format!("{ALGORITHM}:{}", digest_of(&read(&build.generated))),
                ),
        )
        .expect("the captured map is written");

        let map = build.loaded();
        // a five line prelude, and every line after it the `.by` line it was
        // written for
        assert!(matches!(
            map.to_source(&build.generated, 5),
            Err(Unmapped::NoSourceLine { .. })
        ));
        assert_eq!(map.to_source(&build.generated, 6).expect("mapped").line, 1);
        assert_eq!(map.to_source(&build.generated, 12).expect("mapped").line, 7);
        let file = map
            .generated_from(&build.source)
            .expect("the entry maps the source");
        let columns = &file.columns;
        assert_eq!(columns.len(), 12);
        assert!(columns[..6].iter().all(Vec::is_empty));
        // `print([classify(s) ...` read through the lazy-import holder: the
        // author's `print([`, the transpiler's `_by_lazy.`, the author's
        // `classify(s) for s in `
        assert_eq!(
            columns[10][..3],
            [
                Run {
                    start: 0,
                    end: 7,
                    from: Some((5, 0))
                },
                Run {
                    start: 7,
                    end: 16,
                    from: None
                },
                Run {
                    start: 16,
                    end: 37,
                    from: Some((5, 7))
                },
            ]
        );
        assert!(map.is_launcher(&directory.join("_by_runner.py")));
        assert_eq!(map.by_code().len(), 7);
    }
}
