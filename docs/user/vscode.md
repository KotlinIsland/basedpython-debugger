# vs code

[install bpd](getting-started.md), then add the extension. it is not on the
marketplace yet, so it is installed from the repository:

```sh
git clone https://github.com/KotlinIsland/basedpython-debugger
ln -s "$PWD/basedpython-debugger/editors/vscode" ~/.vscode/extensions/bpd
```

on windows, copy `editors/vscode` to `%USERPROFILE%\.vscode\extensions\bpd`
instead. then reload the window

## launch a program

add this to `.vscode/launch.json`:

```json
{
  "version": "0.2.0",
  "configurations": [
    {
      "type": "bpd",
      "request": "launch",
      "name": "debug this file",
      "program": "${file}",
      "python": "python3.14"
    }
  ]
}
```

set `python` to your project's interpreter, for example
`"${workspaceFolder}/.venv/bin/python"`. bpd does not use the one the python
extension has selected

if your program reads input, add `"console": "integratedTerminal"`. every other
setting is in [configuration](configuration.md)

## where bpd is found

the extension looks for `bpd` on your `PATH`. to use another one, set
`bpd.executable` to its absolute path

## not available in vs code yet

- [attaching](attach.md)
- [debugging child processes](child-processes.md)
- [data flow analysis](data-flow.md)
