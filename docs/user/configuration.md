# configuration

these are the settings of a debug configuration: an entry in
nvim-dap's `dap.configurations.python`, or whatever your editor calls its own.
pycharm sets them from its own settings

the examples are JSON. in neovim's lua, write `"justMyCode": false` as
`justMyCode = false`, and a list like `["a", "b"]` as `{ "a", "b" }`

```json
{
  "type": "bpd",
  "request": "launch",
  "name": "debug the server",
  "program": "${workspaceFolder}/server.py",
  "args": ["--port", "8000"],
  "python": "${workspaceFolder}/.venv/bin/python",
  "justMyCode": false
}
```

## the program

| setting       | default           | what it does                                    |
| ------------- | ----------------- | ----------------------------------------------- |
| `program`     | required          | the script to run                               |
| `args`        | `[]`              | the arguments to give it                        |
| `python`      | `python3`         | the python to run it with: a command, or a path |
| `console`     | `internalConsole` | where it runs. see [below](#console)            |
| `stopOnEntry` | `false`           | stop before the first line                      |

to [attach](attach.md), use `"request": "attach"` and `processId` in place of these

## what stops

| setting                | default | what it does                                                                           |
| ---------------------- | ------- | -------------------------------------------------------------------------------------- |
| `justMyCode`           | `true`  | stop and step only in your own code, not in libraries                                  |
| `stopTheWorld`         | `false` | stop every thread, not only the one that reached the breakpoint                        |
| `debugChildren`        | `false` | debug [child processes](child-processes.md) too                                        |
| `suspendPolicies`      | none    | which [threads](threads.md) a breakpoint stops                                         |
| `attributeBreakpoints` | none    | which breakpoints are [on an attribute](attribute-breakpoints.md#setting-one)          |
| `exceptionClasses`     | none    | rules for [particular exceptions](breakpoints.md#exceptions)                           |
| `catchpoints`          | none    | stop when the program [does something](breakpoints.md#when-the-program-does-something) |

## console

| value                | what the program gets                                    |
| -------------------- | -------------------------------------------------------- |
| `internalConsole`    | the editor's debug console. `input()` does not work here |
| `integratedTerminal` | a terminal in the editor                                 |
| `externalTerminal`   | a terminal in its own window                             |

## variables

how much of each value to show. when something is left out, bpd says which of these
to raise:

```json
"variables": {
  "depth": 3,
  "children": 100,
  "text": 1024,
  "budget": 8192,
  "attributes": true,
  "repr": false
}
```

| setting      | default | what it does                                                                   |
| ------------ | ------- | ------------------------------------------------------------------------------ |
| `depth`      | `3`     | how many levels of nested values to read                                       |
| `children`   | `100`   | how many items of a list, dict or other container                              |
| `text`       | `1024`  | how many characters of a string                                                |
| `budget`     | `8192`  | how many bytes to read altogether                                              |
| `attributes` | `true`  | show an object's attributes                                                    |
| `repr`       | `false` | call `__repr__`. this runs your code, and one that hangs will hang the program |

## other settings

| setting               | default | what it does                                                                                               |
| --------------------- | ------- | ---------------------------------------------------------------------------------------------------------- |
| `watchRecompositions` | `false` | print why each part of a [basedpython-ui](basedpython.md#basedpython-ui) program was drawn, from the start |
| `threadSettleMs`      | `50`    | how long to watch a thread before saying that it is not moving, in milliseconds                            |
| `launcher`            | `false` | `program` is a script that starts the real program, so leave it out of the stack                           |
