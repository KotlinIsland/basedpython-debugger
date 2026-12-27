# django

## templates

set a breakpoint in a template, and the program stops when that line renders. the
stack shows your templates, and the variables view shows the template's context

a line that is only html has nothing to stop on. pycharm won't set a breakpoint
there, and other editors move it to the next line with a tag or a variable

some limits:

- stepping from a template goes into the python underneath, not to the next line of
    the template
- the context can be read and not changed
- jinja2 templates are not supported

## runserver

`runserver` serves your site from a [child process](child-processes.md) so that it
can reload. in pycharm on linux and macos, and for an agent that turned on
`debug_children`, that process is debugged and breakpoints work as they are

anywhere else, turn reloading off:

```json
{
  "type": "bpd",
  "request": "launch",
  "name": "runserver",
  "program": "${workspaceFolder}/manage.py",
  "args": ["runserver", "--noreload"],
  "python": "${workspaceFolder}/.venv/bin/python"
}
```
