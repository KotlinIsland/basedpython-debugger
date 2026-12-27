# breakpoints

a breakpoint that can't be set is shown as not set, with the reason. one in a file
that has not been imported yet waits, and is set when the file is

to stop wherever an attribute is used, see
[attribute breakpoints](attribute-breakpoints.md)

## conditions

a condition is a python expression, and the breakpoint stops only when it is true:

```python
order.total > 100 and order.customer is None
```

a condition that raises an exception stops too, and shows you the exception

## log messages

a breakpoint with a log message prints it and carries on. anything in braces is a
python expression:

```text
charging {customer.name} for {order.total}
```

format specifiers like `{total:.2f}` are not supported: write
`{round(total, 2)}`. for a literal brace, write `{{` or `}}`

## exceptions

- **uncaught exceptions** stops where an exception leaves the program. it is on by
    default in most editors
- **raised exceptions** stops where any exception is raised, caught or not

an exception that ends a `threading.Thread` is caught by `threading`, so only
**raised exceptions** sees it

to treat some exceptions differently, add a rule for the class to the
[configuration](configuration.md). it covers subclasses as well:

```json
"exceptionClasses": [
  { "name": "KeyError", "raised": true, "uncaught": true, "libraries": false },
  { "name": "StopIteration", "raised": false, "uncaught": false, "libraries": false }
]
```

`libraries` is whether to stop inside a library that raises one. when it is
`false`, bpd stops where the exception reaches your code

## when a value changes

a data breakpoint stops after something writes to one particular variable, and
shows the value before and after. stop somewhere the variable exists, find it in
your editor's variables view, and break on its value changing

it works on globals, attributes of an object and entries of a dict. it can't watch
a function's local variables, a property, a `__slots__` attribute or an element of
a list

## when the program does something

a catchpoint stops the program just before it does something: opens a file,
connects a socket, starts a process or imports a module. add them to the
[configuration](configuration.md):

```json
"catchpoints": [
  { "id": 1, "event": "open", "condition": "str(args[0]).endswith('.json')" },
  { "id": 2, "event": "subprocess.Popen" },
  { "id": 3, "event": "socket.*", "log": "{event} {args}" }
]
```

| field       | what it is                                                      |
| ----------- | --------------------------------------------------------------- |
| `id`        | a number of your own, different for each                        |
| `event`     | the event, or a family of them such as `socket.*`               |
| `condition` | a python expression that can use `event` and `args`             |
| `log`       | a message to print instead of stopping                          |
| `custom`    | `true` for an event your program raises itself with `sys.audit` |

the events are python's own
[audit events](https://docs.python.org/3/library/audit_events.html), which also
lists the arguments each one has
