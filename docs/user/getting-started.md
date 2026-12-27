# getting started

## install

```sh
uv add --dev basedpython-debugger
```

one install debugs every supported python on your machine, so it does not need to
be in your project's environment. to install it once, for every project:

```sh
uv tool install basedpython-debugger
```

this also puts `bpd` on your `PATH`, where [neovim](neovim.md) and
[ai agents](agents.md) look for it. if you added it to a project instead, run it
with `uv run bpd`

check that it can debug your python:

```sh
bpd doctor python3.14
```

## what you need

- cpython **3.13** or newer. 3.13, 3.14 and 3.15 are supported, and so are the
    free-threaded 3.14t and 3.15t. [attaching](attach.md) needs 3.14
- linux (x86_64 or aarch64, glibc 2.17 or newer), macos (arm64 or x86_64) or
    windows (x86_64)

## set up your editor

- [pycharm](pycharm.md)
- [neovim](neovim.md)
- [an ai agent](agents.md)

then set a breakpoint, start debugging, and the program stops there

any other editor that speaks the
[debug adapter protocol](https://microsoft.github.io/debug-adapter-protocol/) can
use bpd as well: the command to start is `bpd dap`, and the
[configuration](configuration.md) is the same everywhere
