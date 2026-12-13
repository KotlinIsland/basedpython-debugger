"""writes to a dict a data breakpoint watches — the worst case for a dict watcher

cpython's dict watchers are per dict: a dict nobody watches is never reported
on, and every mutation of one somebody does is, whichever key it is of. so the
dearest thing a data breakpoint can do to a program is watch one key of a dict
the program writes on every iteration of its hottest loop, and that is what
this is: a million writes to `state["hot"]`, every one of them a callback that
compares the key and goes on

the rows put the data breakpoint on three keys. `state["watched"]` is written
fifty times, so it measures the stops on top of the callbacks. `state["quiet"]`
is never written, so it measures the callbacks and no stop at all. and
`untouched["key"]` is a key of a dict the loop never writes, which is the claim
that watching costs a program nothing it does not do to the watched dict

the exit code is the answer, and the printed line is the program's own clock
over its own work. the module level line marked below is where a session is held
to set the data breakpoint, before the clock starts
"""

import sys
import time

ROUNDS = 1_000_000
EVERY = 20_000
ANSWER = 3_500_000

state = {"hot": 0, "watched": -1, "quiet": 0}
elsewhere = {"hot": 0}
untouched = {"key": 0}


def churn(rounds):
    total = 0
    for index in range(rounds):
        state["hot"] = index
        elsewhere["hot"] = index
        if index % EVERY == 0:
            state["watched"] = index  # data breakpoint reached fifty times
        total += state["hot"] & 7
    return total


STARTED = time.perf_counter()  # held here to set the data breakpoint
RESULT = churn(ROUNDS)

print(f"bpd-bench {(time.perf_counter() - STARTED) * 1_000_000:.0f}", flush=True)
sys.exit(0 if RESULT == ANSWER else 1)
