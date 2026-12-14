#!/usr/bin/env bash
# build one platform's release of bpd, and prove it works before it is a file
# anybody could publish
#
# usage:
#
#   scripts/build_release.sh <version> <platform tag> <tag>=<interpreter>...
#
# for example, on a mac:
#
#   scripts/build_release.sh 0.0.1a1 macosx_11_0_arm64 \
#     3.13=/opt/python/3.13/bin/python3.13 3.14=…
#
# it runs on every platform a release is built for, which is why it is a script
# rather than steps in a workflow: the linux wheels are built inside a manylinux
# container and the others on the runner itself, and two copies of this would be
# two copies that drift
#
# the last three things it does are the ones worth having. a layout that
# assembles and verifies and cannot launch is the failure this whole crate was
# written against, so the wheel is installed with a real pip into a real venv
# and **every interpreter it carries an agent for is launched through it**
set -euo pipefail

if [ "$#" -lt 3 ]; then
    echo "usage: $0 <version> <platform tag> <tag>=<interpreter>..." >&2
    exit 2
fi

version=$1
platform=$2
shift 2

# what cargo leaves the agent called, and what the binary is called, both of
# which are the platform's rather than a choice. `bpd-release` joins its own
# answer for the agent's name inside the layout, so this is only about finding
# what was just built
case "$(uname -s)" in
    Darwin) agent=libbpd_agent.dylib exe= ;;
    Linux) agent=libbpd_agent.so exe= ;;
    MINGW* | MSYS* | CYGWIN*) agent=bpd_agent.dll exe=.exe ;;
    *)
        echo "$0: $(uname -s) is not a platform bpd is released for" >&2
        exit 1
        ;;
esac

root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

staged=target/release-agents
layout=target/release-layout
dist=dist
rm -rf "$staged" "$layout" "$dist"

# one agent per interpreter. each build is against a different cpython, so each
# one has to be copied out before the next overwrites it — an agent that is
# still the previous interpreter's is one that imports and reads the wrong
# offsets, and nothing downstream can tell
carried=()
for pair in "$@"; do
    tag=${pair%%=*}
    python=${pair#*=}
    if [ "$tag" = "$pair" ] || [ -z "$python" ]; then
        echo "$0: \`$pair\` is not <tag>=<interpreter>" >&2
        exit 2
    fi

    # what the interpreter says it is, against what the tag claims. an agent
    # filed under a tag it was not built for is a release that refuses at
    # import on somebody else's machine, and this is the only moment both
    # halves are in one place
    said=$("$python" -c 'import sys, sysconfig; print("%d.%d%s" % (sys.version_info[0], sys.version_info[1], "t" if sysconfig.get_config_var("Py_GIL_DISABLED") else ""))')
    if [ "$said" != "$tag" ]; then
        echo "$0: \`$python\` says it is $said and it was given as $tag" >&2
        exit 1
    fi

    PYO3_PYTHON=$python cargo build --locked --release -p bpd_agent
    mkdir -p "$staged/$tag"
    cp "target/release/$agent" "$staged/$tag/$agent"

    # the stamp `bpd attach` reads before it loads an agent into somebody's
    # running program, which a linker once dropped from the aarch64 linux
    # build while every other check passed. here it is a minute in, rather
    # than the attach at the end. windows attaches to nothing
    if [ "$agent" != bpd_agent.dll ]; then
        stamps=$(LC_ALL=C grep -a -o 'bpd-agent-built-for=[0-9.t]*' "$staged/$tag/$agent" | sort -u || true)
        if [ "$stamps" != "bpd-agent-built-for=$tag" ]; then
            echo "$0: the agent built for $tag carries \`${stamps:-no stamp}\` rather than" >&2
            echo "\`bpd-agent-built-for=$tag\`, which bpd attach reads before it loads one into" >&2
            echo "a running program" >&2
            exit 1
        fi
    fi
    carried+=(--agent "$tag=$staged/$tag/$agent")
done

cargo build --locked --release --bin bpd
cargo build --locked --release --bin bpd-release

# macos gives a task port for another process — which attaching to a running
# program needs — only to a binary signed with this entitlement, and cargo signs
# what it links ad hoc with none. signed before it is assembled, so the digest
# the layout's manifest records is the digest of what ships
if [ "$(uname -s)" = Darwin ]; then
    codesign --force --sign - --entitlements crates/bpd/debugger.entitlements \
        target/release/bpd
fi

release=target/release/bpd-release$exe
"$release" assemble --binary "target/release/bpd$exe" "${carried[@]}" --out "$layout"
"$release" verify "$layout"
"$release" wheel --layout "$layout" --version "$version" --platform "$platform" --out "$dist"

# and now the half no assertion about a zip can stand in for. the venv is built
# with the **oldest** interpreter carried, and every one of them is then debugged
# through the wheel installed into it — which is what a per-interpreter wheel
# could not do, and what the whole `py3-none-<platform>` decision rests on
first=$1
venv=target/release-venv
rm -rf "$venv"
"${first#*=}" -m venv "$venv"
if [ -d "$venv/Scripts" ]; then
    bin=$venv/Scripts
else
    bin=$venv/bin
fi
"$bin/python$exe" -m pip install --disable-pip-version-check "$dist"/*.whl

for pair in "$@"; do
    ran=$("$bin/bpd$exe" launch --python "${pair#*=}" -c 'print("the-program-ran")')
    if [ "$ran" != "the-program-ran" ]; then
        echo "$0: the installed wheel could not debug ${pair%%=*}: said \`$ran\`" >&2
        exit 1
    fi
    echo "$0: the installed wheel debugged ${pair%%=*}"
done

# the entitlement is read off the binary pip installed, since that is what
# ships. attaching does not prove it on the release's runners: their task port
# right is opened, which lets a bpd with no entitlement attach as well
if [ "$(uname -s)" = Darwin ]; then
    if ! codesign -d --entitlements - "$bin/bpd" 2>/dev/null | grep -q com.apple.security.cs.debugger; then
        echo "$0: the installed bpd is not signed with com.apple.security.cs.debugger," >&2
        echo "and on a mac whose task port right is macos's own it could not attach" >&2
        exit 1
    fi
    echo "$0: the installed bpd carries com.apple.security.cs.debugger"
fi

# and attaching, on the two platforms it is built for: a program the installed
# wheel did not start, attached to and given back. an interpreter older than
# PEP 768 is refused, by name
case "$(uname -s)" in
    Darwin | Linux)
        marker=$(mktemp -d)
        cat >"$marker/target.py" <<'TARGET'
import ctypes, os, sys, time
if sys.platform == "linux":
    # PR_SET_PTRACER, PR_SET_PTRACER_ANY: yama lets a process that is not this
    # one's ancestor in only when it is asked to
    ctypes.CDLL(None).prctl(0x59616D61, ctypes.c_ulong(-1), 0, 0, 0)
print("ready", flush=True)
while not os.path.exists(sys.argv[1]):
    time.sleep(0.01)
TARGET
        for pair in "$@"; do
            tag=${pair%%=*}
            rm -f "$marker/go" "$marker/said"
            "${pair#*=}" "$marker/target.py" "$marker/go" >"$marker/said" &
            pid=$!
            for _ in $(seq 600); do
                grep -q ready "$marker/said" && break
                sleep 0.05
            done
            if ! grep -q ready "$marker/said"; then
                echo "$0: $tag did not start the program to attach to" >&2
                exit 1
            fi
            case "$tag" in
                3.13*)
                    if refused=$("$bin/bpd$exe" attach "$pid" 2>&1); then
                        echo "$0: the installed wheel attached to $tag, which has no PEP 768" >&2
                        exit 1
                    fi
                    case "$refused" in
                        *"needs 3.14 or newer"*) ;;
                        *)
                            echo "$0: attaching to $tag was refused without saying why: $refused" >&2
                            exit 1
                            ;;
                    esac
                    ;;
                *)
                    attached=$("$bin/bpd$exe" attach "$pid")
                    case "$attached" in
                        *"detached, and pid $pid is running"*) ;;
                        *)
                            echo "$0: the installed wheel could not attach to $tag: said \`$attached\`" >&2
                            exit 1
                            ;;
                    esac
                    ;;
            esac
            touch "$marker/go"
            wait "$pid"
            echo "$0: the installed wheel attached to $tag, or refused it by name"
        done
        rm -rf "$marker"
        ;;
esac

ls -l "$dist"
