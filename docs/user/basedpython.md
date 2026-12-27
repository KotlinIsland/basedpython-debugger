# basedpython

bpd debugs [basedpython](https://github.com/KotlinIsland/basedpython) as you wrote
it. breakpoints go in your `.by` files, and the stack, tracebacks and variables all
refer to them, not to the python they are compiled to

in [pycharm](pycharm.md), debug a `.by` file as you would any other.
[data flow analysis](data-flow.md) works in `.by` files too

if you edit a `.by` file after it was built, bpd refuses to start rather than show
you the wrong lines. run it again to rebuild it

## from the command line

`by run` can start your program under bpd on linux and macos. save this as
`bpd-launcher`, and make it executable:

```sh
#!/bin/sh
python="$1"
shift
exec bpd launch --python "$python" "$@"
```

then:

```sh
by run --launcher ./bpd-launcher demo
```

## basedpython-ui

for a basedpython-ui program, bpd can tell you why each part of the ui was drawn
again: which state changed, and the line that changed it. pycharm shows it in the
**basedpython recompositions** tool window, and an agent has the `recompositions`
tool
