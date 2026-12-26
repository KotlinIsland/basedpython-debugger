# basedpython-debugger

`bpd` — a debugger for python and [basedpython](https://github.com/KotlinIsland/basedpython),
written in rust, built on PEP 669 (`sys.monitoring`)

```sh
uv tool install basedpython-debugger    # or pip install it, into a venv
bpd doctor                              # can this interpreter be debugged, and if not, why
```

this wheel carries a native `bpd` binary and one agent per interpreter it can
debug. nothing in it is imported by the python that installed it, so one install
debugs every supported interpreter on the machine, not only its own

## what it is for

a debugger is a measuring instrument, so the rule is: **if `bpd` reports it, it
is true, and if it cannot know, it says so.** a breakpoint that cannot bind is
reported unbound with the reason, an expression that raises returns the
exception, and an interpreter `bpd` cannot debug is refused naming why

- **fast because of its architecture** — `sys.monitoring` callbacks run in rust,
    and a line with no breakpoint is switched off the first time it is seen. there
    is no `sys.settrace` path
- **one session, two front ends** — `bpd dap` speaks the debug adapter protocol
    for editors, and `bpd mcp` speaks the model context protocol for ai agents.
    both reach the same capabilities, and a test fails when one reaches something
    the other does not
- **breakpoints** with conditions, hit counts and log messages, exception
    breakpoints by class, stepping, smart step into, and restarting a frame —
    including retrying a call that raised
- **catchpoints** — stop when the program raises a PEP 578 audit event, such as
    `open`, `subprocess.Popen` or `socket.connect`, before the file is opened or
    the process started
- **data breakpoints** — stop after a write to a global, an attribute or a dict
    entry, with what it held before and after
- **attribute breakpoints** — set on the line that declares an attribute, and
    stop before each read or write of it, on every instance of the class
- **attach** to a python 3.14 program that is already running, through PEP 768,
    and give it back running — on linux and macos
- **child processes** — a child the program starts can be debugged as a session
    of its own, which is what django's `runserver` reloader needs
- **django templates** — breakpoints in template files, and template frames in
    the stack
- **basedpython** — breakpoints in `.by` files, through a source map that is
    verified against both files before it is trusted

## using it

```sh
bpd launch --python python3.14 script.py   # run a program under the debugger
bpd attach 4242                            # where every thread of pid 4242 is
bpd dap                                    # for an editor, on stdin and stdout
bpd mcp                                    # for an ai agent, on stdin and stdout
```

**neovim**, with `nvim-dap`:

```lua
require("dap").adapters.bpd = { type = "executable", command = "bpd", args = { "dap" } }
require("dap").configurations.python = {
  { type = "bpd", request = "launch", name = "bpd", program = "${file}", python = "python3.14" },
}
```

**an ai agent**, in its MCP configuration:

```json
{ "mcpServers": { "bpd": { "command": "bpd", "args": ["mcp"] } } }
```

**pycharm**: the basedpython plugin bundles `bpd` and can debug through it

## what it runs on

- cpython **3.13**, **3.14** and **3.15**, and the free-threaded **3.14t** and
    **3.15t**. there is no support for anything older, and none is planned:
    `sys.monitoring` is the whole event model
- linux (x86_64 and aarch64, glibc 2.17 or newer), macos (arm64 and x86_64) and
    windows (x86_64)
- attaching needs python 3.14 or newer, and is built on linux and macos. on
    macos the `bpd` in this wheel is signed with the debugger entitlement that
    attaching needs

this is an early alpha. what is built is tested against real interpreters on
every platform above, and what is not built says so

## links

- [repository](https://github.com/KotlinIsland/basedpython-debugger)
- [design and feature docs](https://github.com/KotlinIsland/basedpython-debugger/tree/main/docs/development)
- [releases](https://github.com/KotlinIsland/basedpython-debugger/releases)
- [issues](https://github.com/KotlinIsland/basedpython-debugger/issues)
