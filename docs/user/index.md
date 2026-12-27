# basedpython-debugger

`bpd` is a fast debugger for python and
[basedpython](https://github.com/KotlinIsland/basedpython). it works in pycharm,
vs code and neovim, and ai agents can drive it too

[get started](getting-started.md)

## see what will happen next

![stopped on line 2 of a function, with each condition below marked true or false, the code that will not run greyed out, and the values the last line will use](images/data-flow.png)

[data flow analysis](data-flow.md) takes the values at the line you are stopped
on and works out the code below it: which way each branch goes, what won't run,
and what a variable will hold when you get there

## break on an attribute, not a line

![a breakpoint on the declaration of timeout, and the program stopped in another function at the line about to change it from 30 to 120](images/attribute-breakpoint.png)

an [attribute breakpoint](attribute-breakpoints.md) goes on the line that
declares an attribute, and stops wherever that attribute is read or written, on
any instance

## everything else

- [breakpoints](breakpoints.md): conditions, log messages, exceptions, changes to
    a value, and what a program does, like opening a file
- [stepping and changing course](stepping.md): choose which call to step into,
    restart a frame, move to another line, reload edited code
- [threads](threads.md): stop one thread and leave the rest running, or stop them
    all
- [attach to a running program](attach.md)
- [child processes](child-processes.md) and [django](django.md)
- [basedpython](basedpython.md): debug `.by` files as you wrote them
- [ai agents](agents.md): the same debugger over MCP
