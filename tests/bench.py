#!/usr/bin/env python3
"""Times omvm commands in a scratch state directory, most frequent first.

Usage: OMVM_BIN=target/release/omvm tests/bench.py [RUNS]

Keeps the base and the image that it builds for the next runs; RUNS 0 removes them.
"""
import fcntl
import os
import shutil
import signal
import socket
import statistics
import subprocess
import sys
import time

BIN = os.environ.get("OMVM_BIN", "omvm")
IMAGE = f"{os.path.dirname(os.path.abspath(__file__))}/image.sh"
# Everything a run creates. Unix socket paths must be short, and /tmp is a symlink on macOS.
WORK = f"{os.path.realpath('/tmp')}/omvm-bench-{os.getuid()}"
STATE = f"{WORK}/state"
# The base and the image, the only things that stay between runs.
KEPT = f"{WORK}/kept"
# Without the user's omvm settings.
ENV = {k: v for k, v in os.environ.items()
       if k != "SSH_AUTH_SOCK" and not k.startswith("OMVM_")}
COPY_MIB = 256
SETTLE = 1  # seconds

# Labels in output order: daily commands on a typical VM first, then the rest.
ORDER = [
    "omvm ssh",
    "omvm ssh (auto-start)",
    "run",
    "exec omvm-action id (first)",
    "exec omvm-action id",
    f"cp {COPY_MIB}MiB host->vm",
    f"cp {COPY_MIB}MiB vm->host",
    "list",
    "stop (after work)",
    "stop (after start)",
    "start",
    "create --image",
    "delete -f (image)",
    "image create",
    "create --no-image",
    "stop (minimal)",
    "start (minimal)",
    "delete -f (minimal)",
    "image delete",
]


def clean():
    """Removes the VMs, processes, and files of this run or an interrupted one."""
    if os.path.isdir(STATE):
        subprocess.run([BIN, "delete", "--all", "-f"], env=dict(ENV, OMVM_HOME=STATE),
                       stdout=subprocess.DEVNULL)
    # ssh-agent and whatever omvm left: their command lines name WORK.
    subprocess.run(["pkill", "-KILL", "-f", f"{WORK}/"])
    for entry in os.scandir(WORK):
        if entry.path == KEPT:
            continue
        if entry.is_dir(follow_symlinks=False):
            shutil.rmtree(entry.path)
        else:
            os.unlink(entry.path)


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


def write_script(path, text):
    with open(path, "w") as f:
        f.write(text)
    os.chmod(path, 0o755)


def main():
    runs = int(sys.argv[1]) if len(sys.argv) > 1 else 20
    os.makedirs(WORK, mode=0o700, exist_ok=True)
    # Another run would disturb the timings and share WORK.
    lock = os.open(WORK, os.O_RDONLY)
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        sys.exit("another benchmark is running")
    for sig in (signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, lambda number, _: sys.exit(128 + number))
    clean()
    if runs == 0:
        shutil.rmtree(WORK)
        return
    try:
        bench(runs)
    finally:
        clean()


def bench(runs):
    config = f"{WORK}/config"
    env = dict(ENV, HOME=f"{WORK}/home", OMVM_HOME=STATE, OMVM_CONFIG_DIR=config,
               SSH_AUTH_SOCK=f"{WORK}/agent.sock", OMVM_BIN=BIN, TMPDIR=WORK)
    os.makedirs(env["HOME"])
    if not os.path.isdir(KEPT):
        os.makedirs(STATE, mode=0o700)
        subprocess.run([BIN, "init"], env=env, check=True, stdout=sys.stderr)
        subprocess.run([IMAGE], env=env, check=True, stdout=sys.stderr)
        os.rename(STATE, KEPT)
    os.makedirs(STATE, mode=0o700)
    for name in (".base", ".images"):
        # Links, as omvm never writes a finished base or image.
        shutil.copytree(f"{KEPT}/{name}", f"{STATE}/{name}", symlinks=True, copy_function=os.link)
    os.makedirs(f"{config}/actions")
    os.makedirs(f"{config}/scripts")
    write_script(f"{config}/actions/id", "#!/bin/sh\necho host\n")
    write_script(f"{config}/scripts/noop.sh", "true\n")

    subprocess.Popen(["ssh-agent", "-D", "-a", env["SSH_AUTH_SOCK"]],
                     stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    key = f"{WORK}/key"
    subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", key], check=True)
    while not os.path.exists(env["SSH_AUTH_SOCK"]):
        time.sleep(0.01)
    subprocess.run(["ssh-add", "-q", key], env=env, check=True)

    blob = f"{WORK}/blob"
    with open(blob, "wb") as f:
        for _ in range(COPY_MIB):
            f.write(os.urandom(1 << 20))

    results = {}

    def run(cmd, stdin=b""):
        return subprocess.run(cmd, env=env, input=stdin, capture_output=True)

    def omvm(*args, stdin=b""):
        return run([BIN, *args], stdin=stdin)

    def timed(label, cmd, stdin=b""):
        start = time.perf_counter()
        p = run(cmd, stdin=stdin)
        ms = (time.perf_counter() - start) * 1000
        if p.returncode != 0:
            sys.exit(f"FAIL {label}: {p.stderr.decode(errors='replace')}")
        results.setdefault(label, []).append(ms)

    def timed_omvm(label, *args, stdin=b""):
        timed(label, [BIN, *args], stdin=stdin)

    version = omvm("--version").stdout.decode().strip()
    for i in range(runs):
        print(f"run {i + 1}/{runs}", file=sys.stderr)
        vm, bare, image = f"t{i}", f"b{i}", f"img{i}"
        # As in docs/usage.md: Docker, the SSH agent, host actions, a forwarded port.
        timed_omvm("create --image", "create", vm, "--image", "e2e-tools", "--ssh-agent",
                   "--actions", "-p", f"{free_port()}:8080")
        timed_omvm("omvm ssh", "ssh", vm, stdin=b"true\n")
        timed_omvm("omvm ssh", "ssh", vm, stdin=b"true\n")
        timed_omvm("run", "run", vm, "noop")
        # The first action of a VM also resolves the PATH from the login shell.
        timed_omvm("exec omvm-action id (first)", "exec", vm, "--", "omvm-action", "id")
        timed_omvm("exec omvm-action id", "exec", vm, "--", "omvm-action", "id")
        timed_omvm(f"cp {COPY_MIB}MiB host->vm", "cp", blob, f"{vm}:/home/ubuntu/blob")
        timed_omvm(f"cp {COPY_MIB}MiB vm->host", "cp", f"{vm}:/home/ubuntu/blob",
                   f"{WORK}/out")
        timed_omvm("list", "list")
        timed_omvm("stop (after work)", "stop", vm)
        timed_omvm("start", "start", vm)
        # Stops come after some work, not while the start hooks bring up Docker.
        time.sleep(SETTLE)
        timed_omvm("stop (after start)", "stop", vm)
        timed_omvm("omvm ssh (auto-start)", "ssh", vm, stdin=b"true\n")
        timed_omvm("image create", "image", "create", vm, image)
        timed_omvm("delete -f (image)", "delete", vm, "-f")
        # The minimal VM: no Docker, agent, actions, or ports.
        timed_omvm("create --no-image", "create", bare, "--no-image")
        timed_omvm("stop (minimal)", "stop", bare)
        timed_omvm("start (minimal)", "start", bare)
        timed_omvm("delete -f (minimal)", "delete", bare, "-f")
        timed_omvm("image delete", "image", "delete", image)

    print(f"{version}, {runs} runs, ms")
    width = max(map(len, results))
    print(f"{'command':<{width}}  {'median':>6}  {'min':>6}  {'max':>6}  {'n':>3}")
    for label in ORDER:
        v = results[label]
        print(f"{label:<{width}}  {statistics.median(v):>6.0f}  {min(v):>6.0f}  {max(v):>6.0f}  {len(v):>3}")


if __name__ == "__main__":
    main()
