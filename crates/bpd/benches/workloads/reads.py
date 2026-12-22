"""reads an attribute in a hot loop — the worst case for an attribute breakpoint

an attribute breakpoint is an instruction event on the code that names the
attribute, and an instruction that uses the name can never be forgotten, because
the next object it is used on may be the one being watched. so the dearest one
that never stops is a breakpoint on **another** class's attribute of the same
name as the one the program reads on every iteration of its hottest loop

the rows put the breakpoint on three declarations. `Watched.rare` is read fifty
times, so it measures the stops. `Unrelated.hot` is never read, and shares its
name with what the loop reads a million times. `Unrelated.quiet` is a name the
loop never uses, which is the claim that code naming nothing watched costs
nothing

the exit code is the answer, and the printed line is the program's own clock
over its own work
"""

import sys
import time

ROUNDS = 1_000_000
EVERY = 20_000
ANSWER = 3_000_050


class Watched:
    hot = 3
    rare = 1  # read fifty times


class Unrelated:
    hot = 0  # the same name
    quiet = 0  # another name


def churn(watched, rounds):
    total = 0
    for index in range(rounds):
        total += watched.hot
        if index % EVERY == 0:
            total += watched.rare
    return total


STARTED = time.perf_counter()
RESULT = churn(Watched(), ROUNDS)

print(f"bpd-bench {(time.perf_counter() - STARTED) * 1_000_000:.0f}", flush=True)
sys.exit(0 if RESULT == ANSWER else 1)
