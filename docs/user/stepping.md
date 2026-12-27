# stepping and changing course

step over, step in and step out work as you would expect, and they follow the code
you are in: stepping over an `await` or a `yield` goes to the next line of the same
function

## your code and libraries

by default bpd stops and steps only in your own code. stepping into a library call
goes on to the next function of yours that it calls. to step through the standard
library and installed packages as well, set `justMyCode` to `false` in the
[configuration](configuration.md)

## choose which call to step into

on a line with several calls, **step into target**, or **smart step into** in pycharm, lists them so that you can pick
one:

```python
save(render(load(path)))
```

## restart a frame

runs a function again from the top, without restarting the program. it is useful
when you have stepped past the interesting part, or when the function has just
raised

anything the function already did stays done: a file it wrote is still written. not
every frame can be restarted, and when one can't, bpd says why

## move to another line

**set next statement**, or **jump to cursor**, moves the program to another line of
the function it is in, skipping or repeating the code in between

## reload edited code

edit a function while the program is running, reload it, and the next call runs the
new code. objects and variables keep their values

only the inside of a function can be reloaded. bpd refuses, and changes nothing, if
you:

- changed a function's parameters
- changed code outside a function, such as an import, a class attribute or a new
    function
- are stopped in the function you changed. step out of it first

reloading is available in [pycharm](pycharm.md) and to [ai agents](agents.md)
