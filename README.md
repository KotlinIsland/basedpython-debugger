# basedpython-debugger

`bpd` is a fast debugger for python and
[basedpython](https://github.com/KotlinIsland/basedpython). it works in pycharm,
vs code and neovim, and ai agents can drive it too

```sh
uv tool install basedpython-debugger
```

**[read the docs](https://kotlinisland.github.io/basedpython-debugger/)**

## see what will happen next

data flow analysis takes the values at the line you are stopped on and works out
the code below it: which way each branch goes, what won't run, and what a
variable will hold when you get there

![stopped on line 2 of a function, with each condition below marked true or false, the code that will not run greyed out, and the values the last line will use](docs/user/images/data-flow.png)

[data flow analysis](https://kotlinisland.github.io/basedpython-debugger/data-flow/)
is shown in `.by` files by the basedpython plugin for pycharm

## break on an attribute, not a line

put a breakpoint on the line that declares an attribute, and the program stops
wherever that attribute is read or written, on any instance

![a breakpoint on the declaration of timeout, and the program stopped in another function at the line about to change it from 30 to 120](docs/user/images/attribute-breakpoint.png)

[attribute breakpoints](https://kotlinisland.github.io/basedpython-debugger/attribute-breakpoints/)
work in python and basedpython

## and the rest

- [breakpoints](https://kotlinisland.github.io/basedpython-debugger/breakpoints/)
    with conditions and log messages, on exceptions, on changes to a value, and on
    what a program does, like opening a file
- [reload edited code, restart a frame, or move to another line](https://kotlinisland.github.io/basedpython-debugger/stepping/)
    without restarting the program
- [attach to a running program](https://kotlinisland.github.io/basedpython-debugger/attach/)
- [django templates and `runserver`](https://kotlinisland.github.io/basedpython-debugger/django/)
- [the same debugger for ai agents](https://kotlinisland.github.io/basedpython-debugger/agents/),
    over MCP

needs cpython 3.13 or newer, on linux, macos or windows. bpd is an early alpha

to work on bpd itself, see [CONTRIBUTING.md](CONTRIBUTING.md)
