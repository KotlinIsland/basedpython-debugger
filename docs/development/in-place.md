# debugging a program run in place

`by run --in-place` runs a basedpython program against the project's own
directories rather than a tree staged into a temporary directory. bpd debugs it
the way it debugs a staged one: be the process `by run` starts, with
`--launcher`, and set breakpoints on the `.by` and `.py` files of the project

```sh
by run --in-place --launcher ./bpd-launcher main
```

with `bpd-launcher` the script [debugging a `.by` program](source-mapping.md#debugging-a-by-program)
gives. a breakpoint in `app/views.by` stops on that line, a breakpoint in
`manage.py` stops on that one, and a stack through both shows each at its own
file, with the runner under them left out

## where the map is

`by run --in-place` transpiles into a cache outside the project, under the user
cache directory, and starts its runner out of a **run directory** there:
`basedpython-run/<project>/runs/<digest>/`. the runner, `_by_sourcemap.py` and
`_by_project.py` are in it, as they are at the top of a staged tree. so bpd finds
the map exactly where it finds a staged tree's — beside the runner it was handed,
which the map names as its `LAUNCHER` — and nothing about the cache's layout is
assumed. see [how bpd finds the map](source-mapping.md#how-bpd-finds-the-map)

what tells the two kinds of run apart is `_by_project.py`'s `IN_PLACE`, the name
the runner itself switches on. the rest of what changes is a consequence of what
is no longer copied:

| a staged tree                                                              | a run in place                                                                                    |
| -------------------------------------------------------------------------- | ------------------------------------------------------------------------------------------------- |
| a `.by`'s python is in the tree, at the module's place                     | it is an object of the cache, named by its own bytes; the map's key is that path                  |
| a hand-written `.py` is copied into the tree, and `CARRIED` names the copy | it runs from where it is, and `CARRIED` is empty                                                  |
| a `.by` saved since the transpile makes the whole map stale                | it makes that module's entry stale, and the runner transpiles the module again as it imports it   |
| an edit is staged into the tree by `by restage`, which rewrites the map    | the map is never rewritten; `by retranspile` writes the module's transpile into the run directory |
| a python the program starts cannot import a `.by`                          | it can, through the run directory's `boot/`                                                       |

## a module saved while the program runs

the runner of a program run in place checks each `.by` module against the digest
it was transpiled from every time it loads it, on an import and on a reload. one
saved since is transpiled again by `by retranspile`, run by the program itself,
and the program runs the new transpile, compiled at the `.by`'s new lines

so a `.by` that moved is one module's stale transpile there, and not a stale
build: bpd keeps the map, and the entry of that `.by` is held to the rule a map
entry always is, at the moment a line is mapped through it rather than once at
launch. what that comes to:

- **a breakpoint in a module compiled again** binds in the new code. a reload
    or an `exec` of the file is a code tree no binding has seen, and the set is
    resolved against it as it arrives — see
    [a module compiled again](breakpoints.md#a-module-compiled-again)
- **a module that did not check** when it was transpiled again runs its last
    transpile, at the lines of its python, and the runner says no frame names a
    line of it. bpd says the same: such a frame is reported at its generated
    location, with `Unmapped::SourceChanged` naming the `.by`, rather than at a
    `.by` line out of a table about the file as it was — see
    [a `.by` saved since its python was transpiled](source-mapping.md#a-by-saved-since-its-python-was-transpiled)
- **the source beside a frame** of a module compiled again is proved against the
    transpile bpd holds for it, which is the run's until a replacement hands it
    another. until then it is refused as not the code the frame runs, which is
    true

## replacing code in place

a hot reload of a staged tree is `by restage` writing the edit into the tree and
the map beside it, then `replaceCode` with `remap`. in place there is no tree to
write into — `by restage` refuses a run directory, which has no `_by_build.json`
— and the map in the run directory is never rewritten, because every python the
program starts reads it

so the transpile comes with the request. whoever drives bpd runs

```sh
by retranspile RUN_DIR app/views.by
```

with `RUN_DIR` the directory of the `_by_runner.py` the program was launched as.
it is the command the runner runs itself, checks the module out of the project as
it is now with the gate `by run` uses, writes the transpile into the run
directory's `retranspiled/`, and prints one json object for the file: where the
transpile is, the `.by`, its line table and columns packed as the map packs them,
and both digests. that object goes on the replacement as it was printed:

|      | request                                          |
| ---- | ------------------------------------------------ |
| DAP  | `bpd/replaceCode` with `retranspiled: [answer]`  |
| MCP  | `replace_code` with `retranspiled: [answer]`     |
| rust | `Debuggee::replace_retranspiled(files, answers)` |

bpd checks each answer as it checks the map — both digests against disk, its
tables by the map's own grammar — and refuses one whose `.by` is not one of the
run's modules, or has moved on since it was transpiled. the answer then takes the
place of the entry the `.by` had, the whole breakpoint set is armed against the
map that results, and the code is compiled through the new table, in the one
message a remap is — see [`remap`](hot-code-replacement.md#remap-and-why-it-is-not-its-own-request).
the answers are kept with the map, so reading it again takes them again

a `.by` named without its answer is refused as `NotTheSameSource`: the transpile
the run made is the code that is running, and compiling it would answer
"nothing changed" about a file that just did. an answer that was refused because
the module does not check carries its diagnostics, and is the caller's to show;
it is not one bpd is handed

a module the program reloaded after the edit has two module-level code objects,
the one it first imported and the one the reload made, and replacing it is
refused as `CompiledMoreThanOnce`, which it is for any program

## a python the program starts

a child — `subprocess`, multiprocessing's spawn, django's autoreloader — imports
the project's `.by` modules through the run directory's `boot/sitecustomize.py`,
which the runner puts at the head of the program's `PYTHONPATH` before the
program's first line. [`debugChildren`](subprocesses.md), turned on at that line
or after it, puts bpd's own hook in front of it: a child enters bpd's hook first,
the hook runs the `sitecustomize` the child would otherwise have run — the run's
bootstrap — and the bootstrap runs the environment's own after it. so a
breakpoint in a `.by` binds in the child as it does in the program, and the
child's session maps through the map the program's does

## what is not covered

- **a frame of code from before an edit.** a function the program imported
    before a `.by` was saved, and still holds, runs the code it was compiled
    with, at that code's own lines. bpd reports a stop in it at those lines, as
    it does for any python file edited under a running program, and the source
    beside it is refused as not the code that is running. telling that code from
    the new code by proof — compiling each transpile bpd holds and finding the
    frame's code object in one of them — is not built
- **a module compiled again by the runner, not by a replacement**, has no entry
    in bpd until a replacement hands it one, so the source beside its frames is
    refused. the runner's answer is held in the program's memory alone; a
    `by retranspile` that also wrote it into `retranspiled/` beside the transpile
    would let bpd read it there
