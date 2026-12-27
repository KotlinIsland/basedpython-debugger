# attach to a running program

bpd can debug a program that is already running, without restarting it. it needs
**python 3.14 or newer**, on linux or macos

- in **pycharm**, choose **run | attach to process**
- in **neovim**, use the attach configuration on the [neovim](neovim.md) page
- an **ai agent** has an `attach` tool

in another editor, use a configuration with the process id:

```json
{ "type": "bpd", "request": "attach", "processId": 4242 }
```

the program keeps running when you attach. set a breakpoint or pause it to stop it,
and when you disconnect it carries on without the debugger

for a quick look at a program that seems stuck, this prints where each of its
threads is, and leaves it running:

```sh
bpd attach 4242
```

## when it won't attach

`bpd doctor python3.14` says whether attaching can work on your machine, and a
refusal says what is in the way. the usual reasons:

- **another user's program.** bpd attaches only to programs you run yourself
- **remote debugging is off.** the program was started with
    `PYTHON_DISABLE_REMOTE_DEBUG` or `-X disable-remote-debug`
- **linux, with `ptrace_scope` set to 1**, which is common on ubuntu. run bpd with
    the `CAP_SYS_PTRACE` capability, or have the program allow it with
    `prctl(PR_SET_PTRACER, …)`
- **macos, with a hardened python.** some python builds refuse every debugger. use
    one from uv or homebrew, or start the program under bpd
- **macos, and it waits without attaching.** macos may be asking for an
    administrator's password
