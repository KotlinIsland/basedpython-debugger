# ai agents

an agent can use bpd to find out what a program really did, instead of adding print
statements. it reaches everything the debugger can do, through MCP

add bpd to your agent's MCP configuration:

```json
{
  "mcpServers": {
    "bpd": { "command": "bpd", "args": ["mcp"] }
  }
}
```

in claude code:

```sh
claude mcp add bpd -- bpd mcp
```

then ask in your own words:

> use bpd to find out what sets `client.timeout` to 120

> `test_checkout` fails. debug it and tell me where the total goes wrong

if your project's python is not `python3`, tell the agent which one to use

## prompts

for some common problems, bpd has prompts, which most clients show as slash
commands:

| prompt             | what it finds                                       |
| ------------------ | --------------------------------------------------- |
| `nth_call`         | what happens on a particular call of a function     |
| `step_until`       | the line where something becomes true               |
| `what_changed`     | what is different between two points in the program |
| `why_wont_it_stop` | why a program hangs or never reaches a breakpoint   |

## share your debug session

in [pycharm](pycharm.md), with the IDE's MCP server turned on, an agent can join the
session you are in. it sees the program where you are stopped, and you see what it
does. breakpoints, and starting and stopping the program, stay yours

## what to be careful of

an agent with bpd can run any code that you can. it evaluates expressions inside
your program, so point it at a development environment and not at production
