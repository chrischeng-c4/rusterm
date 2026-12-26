"""Local protocol fixture for the CI of Rusterm, which has no Rush checkout.

It keeps to what the real daemon does around a handover: it holds `daemon.lock`
and `state/state.lock` while it lives and gives them back in this order, a second
one ends with 0, one that cannot read its state ends with 1, and a candidate that
nobody activates ends with 0 after 10 s.

A test makes one build late or broken with an empty file `<what>-<x>` in the
folder, where `<x>` is the letter that the commit of the build is made of. What
waits goes on when the test removes the file. When it takes effect, there is a
file `held-<what>-<x>`, so a test need not guess how fast the stand-in is:

    idle            it is not busy at the first `prepare_upgrade`
    slow-start      it has the locks and does not answer yet
    slow-end        it was told to stop and has not removed anything yet
    slow-unlock     it has removed its files and still holds the locks
    exit-0, exit-1  it ends right after its start with this code
    killed          SIGTERM ends it at its start, or with bad-state after it said so
    bad-state       its state is not in order
    mute-<op>       it does what `<op>` asks and never answers
    drop-<op>       it neither does it nor answers
    lose-<op>       as drop-<op>, for the first such question only
    half-active     its answer to `activate` breaks off, and mute-active follows
    refuse-active   it says no to `activate` and stays a candidate
    other-pid       it gives the number in this file as its own
    mute-active     after `activate` it answers nothing, not even that

`starts.log` gets a line for each start: the letter, and `candidate` or `plain`.
"""
import fcntl
import json
import os
from pathlib import Path
import signal
import socket
import sys
import time

build_id, *args = sys.argv[1:]
if args[0] != "--daemon":
    sys.exit(2)
root = Path(args[args.index("--dir") + 1])
candidate = "--candidate" in args
pid = os.getpid()
pidfile = root / "daemon.pid"
gatefile = root / "limit"
endpoint = root / "rpc.sock"
# A test that failed must not leave a process behind for long.
ends_at = time.monotonic() + 300


def told(what):
    return (root / f"{what}-{build_id[0]}").exists()


def number():
    other = root / f"other-pid-{build_id[0]}"
    return int(other.read_text()) if other.exists() else pid


def held(what):
    if told(what):
        (root / f"held-{what}-{build_id[0]}").touch()


def wait_while(what):
    held(what)
    while told(what) and time.monotonic() < ends_at:
        time.sleep(0.01)


def lock(path, code):
    held = open(path, "a")
    try:
        fcntl.flock(held, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        sys.exit(code)
    return held


with (root / "starts.log").open("a") as log:
    log.write(f"{build_id[0]} {'candidate' if candidate else 'plain'}\n")
daemon_lock = lock(root / "daemon.lock", 0)
(root / "state").mkdir(exist_ok=True)
state_lock = lock(root / "state" / "state.lock", 1)
for code in (0, 1):
    if told(f"exit-{code}"):
        sys.exit(code)
if told("killed") and not told("bad-state"):
    os.kill(pid, signal.SIGTERM)
pidfile.write_text(str(pid))
wait_while("slow-start")
busy = not told("idle")
prepared = False
activated = False
# Clients that wait for an answer that does not come.
silent = []
endpoint.unlink(missing_ok=True)
with socket.socket(socket.AF_UNIX) as server:
    server.bind(str(endpoint))
    server.listen()
    server.settimeout(0.25)
    alone_at = time.monotonic() + 10
    while time.monotonic() < ends_at:
        if candidate and time.monotonic() > alone_at:
            break
        try:
            client, _ = server.accept()
        except socket.timeout:
            continue
        client.settimeout(5)
        line = client.makefile("rb").readline()
        if not line:
            client.close()
            continue
        request = json.loads(line)
        op = request["op"]
        if told(f"lose-{op}"):
            held(f"lose-{op}")
            (root / f"lose-{op}-{build_id[0]}").unlink()
            silent.append(client)
            continue
        if told(f"drop-{op}"):
            held(f"drop-{op}")
            silent.append(client)
            continue
        ends = False
        reply = {"ok": True}
        if op == "status":
            reply.update(daemon_pid=number(), state_ok=not told("bad-state"), candidate=candidate,
                         gate_limit=int(gatefile.read_text()) if gatefile.exists() else 1,
                         build={"build_id": build_id, "protocol_version": 2,
                                "state_schema_version": 1})
        elif op == "set_gate":
            gatefile.write_text(str(request["limit"]))
        elif op == "cancel_upgrade":
            prepared = False
        elif request.get("pid") != number():
            reply["ok"] = False
        elif op == "prepare_upgrade":
            prepared = not busy
            busy = False
            reply["ok"] = prepared
            late = root / "late-when-prepared"
            if prepared and late.exists():
                Path(late.read_text()).touch()
        elif op == "activate" and told("refuse-active"):
            held("refuse-active")
            reply["ok"] = False
        elif op == "activate" and candidate:
            candidate = False
            activated = True
        elif op == "shutdown_for_upgrade" and prepared:
            ends = True
        else:
            reply["ok"] = False
        if op == "activate" and activated and told("half-active"):
            client.sendall(b'{"ok"')
            client.close()
            held("mute-active")
        elif told(f"mute-{op}") or (activated and told("mute-active")):
            held(f"mute-{op}")
            held("mute-active")
            silent.append(client)
        else:
            try:
                client.sendall(json.dumps(reply).encode() + b"\n")
                if op == "status":
                    held("bad-state")
                    if told("killed") and told("bad-state"):
                        os.kill(pid, signal.SIGTERM)
            except OSError:
                pass  # The client did not wait for it.
            client.close()
        if ends:
            break
    wait_while("slow-end")
endpoint.unlink(missing_ok=True)
pidfile.unlink(missing_ok=True)
wait_while("slow-unlock")
daemon_lock.close()
state_lock.close()
