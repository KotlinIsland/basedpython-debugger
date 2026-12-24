# attribute breakpoints

an attribute breakpoint is set on the line that **declares** an attribute, and
stops where the attribute is **used**:

```python
class A:
    b = 1  # the breakpoint is here


a = A()
print(a.b)  # and this is where it stops
```

it is a source breakpoint with one more thing to say — which uses it stops on —
so a condition, a hit count, a log message, a suspend policy and an `after` mean
on it what they mean on a line, in the frame that makes the access

|               | DAP                                                                              | MCP                                                                         |
| ------------- | -------------------------------------------------------------------------------- | --------------------------------------------------------------------------- |
| reads         | `"mode": "attributeRead"` on a breakpoint of `setBreakpoints`                    | `"access": "read"` on a breakpoint of `set_breakpoints`                     |
| writes        | `"mode": "attributeWrite"`                                                       | `"access": "write"`                                                         |
| both          | `"mode": "attributeAccess"`                                                      | `"access": "read_write"`                                                    |
| the stop      | a `stopped` event with reason `breakpoint`, the use and the value in its message | an `attribute_access` reason on the answer of the call that ran the program |
| set on a line | no `mode`, or `"line"`                                                           | no `access`                                                                 |

DAP's modes are advertised as `breakpointModes`, which is how an editor offers
them. a mode that is not advertised is refused rather than set as a line. a client
whose `setBreakpoints` cannot carry a `mode` says it
[by location](dap.md#an-attribute-breakpoint-can-be-said-by-location)

a [data breakpoint](data-breakpoints.md) is the other way round. it is set at a
stop, on one place in one object that exists, sees every write to it whoever
makes it, and sees no read. an attribute breakpoint is set on the source, before
there is any object, covers every instance, and sees what python code does

## what a line declares

- a name the body of a class binds: `b = 1`, `x = y = 1`, `def b(self)`, an
    `import`, a nested class
- a field with only an annotation, `b: int`, which is what a dataclass has
- an attribute a method stores on its first parameter: `self.b = b`

every name the line declares is watched. a line that declares none is refused —
a module's variable, a read, the `class` line itself, a store in a static method
— and the breakpoint does **not** move to a line that does, the way a line
breakpoint moves to the next line with code: the next declaration is another
attribute

a file that is not loaded yet leaves the breakpoint pending, and it binds when
the file is, as a line does. a `.by` file's declaration is found through its
line table, and its uses are reported where they are in the `.by`

## which uses count

a use counts when looking the name up on the object goes through the class that
declares it: the class is in the object's MRO, and no class ahead of it has the
name in its own namespace. so a subclass's instance counts, `A.b` counts, and
`super().b` counts; an unrelated class's `b` does not, and neither does a
subclass that has a `b` of its own. an instance that has its own value counts,
because it is the same attribute — the stop says that the instance is where the
value is

a delete counts as a write, and `a.b += 1` is a read and then a write

the class is known by the qualified name and the first line its body gave it, and
by the file its module or its methods come from. the class `@dataclass(slots=True)`
makes out of the one that was written has them too, so it is still that one. two
classes of the same name in one file are told apart by the line, and a class made
by `type(…)` has none and is never taken for one that was written

## the stop is made before the access

the thread is held at the instruction that is about to use the attribute, part
way through a line, so nothing has been read or stored. the stop says

- whether it is a read, a write or a delete, of what name, on an instance or on
    the class
- **where the value is now**: on the instance, on a class, or nowhere. where a
    descriptor or a `__getattribute__` would decide it, the stop names that
    instead of a value, because asking it would run the program's code
- for a write, the value being assigned. a property's setter or a `__setattr__`
    is what decides whether that is what the attribute then holds

none of that runs the program's code. the object is read off the operand stack,
the classes off their own dicts

the thread cannot be moved with `set_next_statement` from there, for the reason
one [held part way through a line](jumps.md) by a step cannot

## how it sees a use

cpython has no event for an attribute access. the code that names a watched
attribute has `INSTRUCTION` events on, armed as a frame of it is entered and,
when the breakpoint is set, on every frame already on a stack. code that names
nothing watched has none

in the armed code, an instruction that uses no watched name answers `DISABLE`
and is not offered again. one that uses the name is offered every time, because
the next object it is used on may be a watched one

it has `LINE` on as well, and that is for the use a line **begins** with: a chain
in brackets with `a` on one line and `.b` on the next begins the second line with
the read

cpython keeps the instruction a line begins with beside the line's own, and on
3.13 its `INSTRUCTION` event goes missing when `LINE` comes off that place before
the line's event is over. three things did that, and each lost the use:

- the breakpoint was set while a thread was held on that line, by a breakpoint, a
    step or a pause, and asked for instructions without lines
- the breakpoint was set while a thread was held there by a data breakpoint, and
    the line was answered with `DISABLE` as it went on
- the function had a breakpoint on some other line, so every line of it was
    reported once and then forgotten

so `LINE` stays on for as long as the attribute is watched, and a line that
begins with a use is never forgotten. every other line still is. 3.14 and later
report the use either way, and are asked the same thing

the operand stack is read out of cpython's own frame, whose layout bpd measures
before it trusts it. on an interpreter where the measurement does not hold, the
breakpoint is refused

## what is not seen

- `getattr`, `setattr`, `hasattr`, `operator.attrgetter` and any other access
    made in C
- a `match` on a class pattern, `case A(b=1)`
- a write into `__dict__` or `vars(a)`, and one through a `super` the program
    replaced
- a name used bare in the class's own body, which is a variable there
- a greenlet, or anything else that keeps a stack no thread is running, that was
    suspended when the breakpoint was set: it is seen from the next function it
    enters. a generator and a coroutine are seen as they resume
- a class whose `__module__` was changed, when neither its methods nor the module
    it names ties it to the file, or when the file has two classes of that name:
    cpython forgets a class's line when its module is assigned

for the writes among those, a data breakpoint on the one object sees them

## what it costs

measured by the `attribute` group of the
[overhead benchmark](overhead.md#an-attribute-breakpoint-in-milliseconds), over a
loop that reads one attribute a million times:

- code that names nothing watched runs as it does with no breakpoint
- a use of the watched **name** costs about 280 ns, whichever class it turns out
    to be on. a breakpoint on `Unrelated.hot` made a loop reading `watched.hot` ten
    times slower without stopping once, so a common name in a hot loop is felt
- a line that begins with a use has its line event offered every time as well
- a stop and a resume over DAP is about half a millisecond when the machine is
    quiet enough to say
