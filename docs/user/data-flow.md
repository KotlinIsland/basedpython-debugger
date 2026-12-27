# data flow analysis

when the program stops, you know what every variable holds. data flow analysis
uses that to tell you what the code below will do, before you step through it

![stopped on line 2 of a function, with each condition below marked true or false, the code that will not run greyed out, and the values the last line will use](images/data-flow.png)

here the program is stopped on line 2, with `total` at `120`, `coupon` at `None`
and `member` at `True`. nothing below has run yet, and you can already see that:

- `coupon is not None` will be false, so the first branch is greyed out
- `member and total > 100` will be true
- the `else` won't run
- `rate` will be `0.1` by the time it is returned

it updates each time you step

## where it works

in `.by` files, in the basedpython plugin for [pycharm](pycharm.md). it is on by
default, and the switch is in **settings | languages & frameworks | basedpython**

[ai agents](agents.md) can ask for the same facts about a stopped program with the
`facts` tool

## when it says nothing

a condition with no mark is one that could still go either way. bpd only carries a
value forward when nothing can change it on the way, so it leaves out:

- the length of a list, a dict or anything else that can still be added to
- a variable that a loop around the current line changes
- a property, because reading one would run your code
