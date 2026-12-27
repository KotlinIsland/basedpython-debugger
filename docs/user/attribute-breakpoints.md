# attribute breakpoints

something changed `client.timeout`, and you don't know what. put a breakpoint on
the line that declares `timeout`, and the program stops wherever it is used

![a breakpoint on the declaration of timeout, and the program stopped in another function at the line about to change it from 30 to 120](images/attribute-breakpoint.png)

it stops just **before** each read or write, on every instance of the class, and
says what the attribute holds now and what is about to be stored

## setting one

put it on any line that declares an attribute:

```python
class Client:
    timeout = 30  # a value in the class
    retries: int  # an annotation, as in a dataclass

    def __init__(self, name):
        self.name = name  # an assignment to self

    def connect(self): ...  # a method
```

| where                 | how                                                                      |
| --------------------- | ------------------------------------------------------------------------ |
| [pycharm](pycharm.md) | right-click the gutter and choose **add attribute breakpoint**           |
| [vs code](vscode.md)  | set a breakpoint, then edit it and choose its mode                       |
| [neovim](neovim.md)   | set a breakpoint, and name it in `attributeBreakpoints`, as below        |
| [an agent](agents.md) | give the breakpoint an `access` of `"read"`, `"write"` or `"read_write"` |

you choose whether it stops on reads, writes or both. deleting the attribute
counts as a write. conditions and log messages work as they do on any
[breakpoint](breakpoints.md)

where an editor has no way to choose, say it in the
[configuration](configuration.md):

```json
"attributeBreakpoints": [
  { "path": "/home/me/app/client.py", "line": 2, "access": "write" }
]
```

`path` and `line` are where the breakpoint is set. `access` is `read`, `write` or
`read_write`

## what it does not see

- `getattr`, `setattr`, `hasattr` and other access from C code
- a class pattern in a `match`, like `case Client(timeout=30)`
- a write through `__dict__` or `vars()`
- a subclass that declares the same attribute itself, which is a different
    attribute

for a write to one particular object, a
[data breakpoint](breakpoints.md#when-a-value-changes) sees those too

an attribute with a common name slows down a hot loop that uses the name, even on
another class. code that never mentions the name runs at full speed
