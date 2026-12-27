# command line

most of the time your editor runs bpd for you. these are the commands you might use
yourself, and `--help` on any of them lists its options

## `bpd doctor`

says whether a python can be debugged, and why not if it can't:

```sh
bpd doctor python3.14
```

## `bpd attach`

prints where each thread of a running program is, and leaves it running. see
[attach](attach.md):

```sh
bpd attach 4242
```

## `bpd launch`

runs a program under bpd with nothing to stop it. it is a way to check that your
program works with the debugger attached:

```sh
bpd launch --python python3.14 script.py
bpd launch --python python3.14 -m package.module
```

## `bpd dap` and `bpd mcp`

what an editor and an [ai agent](agents.md) start

## `bpd cache`

bpd keeps a small cache, and never clears it by itself. this shows what is in it:

```sh
bpd cache
```

and this empties it, apart from what this version of bpd uses:

```sh
bpd cache clear --keep-current
```
