# neovim

[install bpd](getting-started.md), then add it to
[nvim-dap](https://github.com/mfussenegger/nvim-dap):

```lua
local dap = require("dap")

dap.adapters.bpd = {
  type = "executable",
  command = "bpd",
  args = { "dap" },
}

dap.configurations.python = {
  {
    type = "bpd",
    request = "launch",
    name = "debug this file",
    program = "${file}",
    python = "python3.14",
  },
  {
    type = "bpd",
    request = "attach",
    name = "attach to a process",
    processId = require("dap.utils").pick_process,
  },
}
```

set `python` to your project's interpreter. every other setting is in
[configuration](configuration.md)

[debugging child processes](child-processes.md) and
[data flow analysis](data-flow.md) are not available in neovim yet
