# pycharm

the [basedpython plugin](https://github.com/KotlinIsland/basedpython-intellij)
debugs with bpd. it is where everything in these docs is available, including
[data flow analysis](data-flow.md)

it needs 2026.3 or newer of pycharm pro, intellij idea ultimate or another paid
jetbrains IDE

1. install the plugin
1. open your project and set a breakpoint in the gutter
1. debug the file or test as you usually would

## python files

pycharm's own debugger handles `.py` files until you say otherwise. to debug them
with bpd, open **settings | languages & frameworks | basedpython** and set
**treat .py and .pyi as basedpython** to **always**

## settings

the switch for data flow analysis is under **settings | languages & frameworks |
basedpython**. how much of each value is read is under
**settings | build, execution, deployment | debugger | data views | basedpython**

## attribute breakpoints

right-click the gutter on a line of a class that declares an attribute, and choose
**add attribute breakpoint**. the breakpoint's settings choose whether it stops on
reads, writes or both

## exceptions and catchpoints

in **run | view breakpoints**, add one under **basedpython exceptions** or
**basedpython catchpoints**. see [breakpoints](breakpoints.md) for what each does

## attach

**run | attach to process** lists the python programs you can attach to
