# child processes

if a breakpoint is never reached, the code may be running in another process.
`multiprocessing`, a web server's workers and most auto-reloaders all start one

bpd tells you when your program starts a python child process. to debug the
children as well, turn on `debugChildren`. each one gets a debug session of its own,
with the same breakpoints

| where                                     | how                           |
| ----------------------------------------- | ----------------------------- |
| [pycharm](pycharm.md)                     | on already, except on windows |
| [an agent](agents.md)                     | the `debug_children` tool     |
| [vs code](vscode.md), [neovim](neovim.md) | not available yet             |

a child started with python's `-E`, `-I` or `-S` option can't be debugged
