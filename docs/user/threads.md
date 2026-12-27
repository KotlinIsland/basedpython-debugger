# threads

when a thread stops, **the others keep running**. a server you are debugging goes on
answering requests while you look at one of them

to stop every thread each time instead, set `stopTheWorld` to `true` in the
[configuration](configuration.md)

you can also choose for a single breakpoint:

```json
"suspendPolicies": [
  { "path": "/home/me/app/worker.py", "line": 41, "suspend": "all" }
]
```

`path` and `line` are where the breakpoint is set. `suspend` is one of:

| value    | what stops                              |
| -------- | --------------------------------------- |
| `thread` | the thread that reached the breakpoint  |
| `all`    | every thread                            |
| `none`   | nothing. a log message is still printed |

in pycharm this is the breakpoint's own **suspend** setting

## good to know

- a thread that is stopped still holds its locks, so another thread that needs one
    will wait
- a thread that is busy in C code, such as a long `numpy` call or a blocking read,
    can't be stopped until it returns to python. bpd tells you which ones
