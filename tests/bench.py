#!/usr/bin/env python3
"""Times omvm commands in a scratch state directory, most frequent first.

Usage: OMVM_BIN=target/release/omvm tests/bench.py [RUNS]
"""
import os
import platform
import shutil
import socket
import statistics
import subprocess
import sys
import tempfile
import time

BIN = os.environ.get("OMVM_BIN", "omvm")
BASE = os.environ.get("OMVM_BENCH_BASE", os.path.expanduser("~/.local/share/omvm/.base"))
IMAGE = os.environ.get("OMVM_BENCH_IMAGE",
                       os.path.expanduser("~/.local/share/omvm/.images/e2e-tools"))
COPY_MIB = 256
SETTLE = 1  # seconds

# Labels in output order: daily commands on a typical VM first, then the rest.
ORDER = [
    "ssh NAME.omvm",
    "omvm ssh",
    "ssh NAME.omvm (auto-start)",
    "run",
    "ssh NAME.omvm omvm-action id",
    f"cp {COPY_MIB}MiB host->vm",
    f"cp {COPY_MIB}MiB vm->host",
    "list",
    "stop (after work)",
    "stop (after start)",
    "start",
    "create --image",
    "delete -f",
    "image create",
    "create --no-image",
    "stop (minimal)",
    "start (minimal)",
    "image delete",
]


def clone_dir(src, dst):
    if platform.system() == "Darwin":
        cmd = ["cp", "-ac", src, dst]
    else:
        cmd = ["cp", "-a", "--reflink=auto", "--sparse=always", src, dst]
    subprocess.run(cmd, check=True)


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
    for path, var in ((BASE, "OMVM_BENCH_BASE"), (IMAGE, "OMVM_BENCH_IMAGE")):
        if not os.path.isdir(path):
            sys.exit(f"not found: {path} (set {var})")

    # Keep Unix socket paths short and resolve the /tmp symlink on macOS.
    scratch = os.path.realpath(tempfile.mkdtemp(prefix="omvm-bench.", dir="/tmp"))
    env = {k: v for k, v in os.environ.items()
           if k not in ("SSH_AUTH_SOCK", "OMVM_SSH_AGENT", "OMVM_ACTIONS",
                        "OMVM_DEFAULT_CPU", "OMVM_DEFAULT_MEM")}
    state, config = f"{scratch}/state", f"{scratch}/config"
    env.update(HOME=f"{scratch}/home", OMVM_HOME=state, OMVM_CONFIG_DIR=config,
               SSH_AUTH_SOCK=f"{scratch}/agent.sock")
    os.makedirs(env["HOME"])
    os.makedirs(state, mode=0o700)
    os.makedirs(f"{state}/.images", mode=0o700)
    clone_dir(BASE, f"{state}/.base")
    # A VM as in docs/usage.md: Docker, the SSH agent, host actions, a forwarded port.
    clone_dir(IMAGE, f"{state}/.images/tools")
    os.makedirs(f"{config}/actions")
    os.makedirs(f"{config}/scripts")
    write_script(f"{config}/actions/id", "#!/bin/sh\necho host\n")
    write_script(f"{config}/scripts/noop.sh", "true\n")
    ssh_config = f"{scratch}/ssh_config"
    with open(ssh_config, "w") as f:
        f.write(f'Include "{state}/*/ssh_config"\n')

    agent = subprocess.Popen(["ssh-agent", "-D", "-a", env["SSH_AUTH_SOCK"]],
                             stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    key = f"{scratch}/key"
    subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", key], check=True)
    while not os.path.exists(env["SSH_AUTH_SOCK"]):
        time.sleep(0.01)
    subprocess.run(["ssh-add", "-q", key], env=env, check=True)

    blob = f"{scratch}/blob"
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

    def ssh(label, name, command="true"):
        # What editors and other SSH clients run, through omvm's ProxyCommand.
        timed(label, ["ssh", "-F", ssh_config, "-o", "BatchMode=yes",
                      "-o", "GlobalKnownHostsFile=/dev/null", f"{name}.omvm", command])

    version = omvm("--version").stdout.decode().strip()
    try:
        for i in range(runs):
            print(f"run {i + 1}/{runs}", file=sys.stderr)
            vm, bare, image = f"t{i}", f"b{i}", f"img{i}"
            timed_omvm("create --image", "create", vm, "--image", "tools", "--ssh-agent",
                       "--actions", "-p", f"{free_port()}:8080")
            ssh("ssh NAME.omvm", vm)
            ssh("ssh NAME.omvm", vm)
            timed_omvm("omvm ssh", "ssh", vm, stdin=b"true\n")
            timed_omvm("run", "run", vm, "noop")
            ssh("ssh NAME.omvm omvm-action id", vm, "omvm-action id")
            timed_omvm(f"cp {COPY_MIB}MiB host->vm", "cp", blob, f"{vm}:/home/ubuntu/blob")
            timed_omvm(f"cp {COPY_MIB}MiB vm->host", "cp", f"{vm}:/home/ubuntu/blob",
                       f"{scratch}/out")
            timed_omvm("list", "list")
            timed_omvm("stop (after work)", "stop", vm)
            timed_omvm("start", "start", vm)
            # Stops come after some work, not while the start hooks bring up Docker.
            time.sleep(SETTLE)
            timed_omvm("stop (after start)", "stop", vm)
            ssh("ssh NAME.omvm (auto-start)", vm)
            timed_omvm("image create", "image", "create", vm, image)
            timed_omvm("delete -f", "delete", vm, "-f")
            # The minimal VM: no Docker, agent, actions, or ports.
            timed_omvm("create --no-image", "create", bare, "--no-image")
            timed_omvm("stop (minimal)", "stop", bare)
            timed_omvm("start (minimal)", "start", bare)
            timed_omvm("delete -f", "delete", bare, "-f")
            timed_omvm("image delete", "image", "delete", image)
    finally:
        omvm("delete", "--all", "-f")
        agent.terminate()
        shutil.rmtree(scratch, ignore_errors=True)

    print(f"{version}, {runs} runs, ms")
    width = max(map(len, results))
    print(f"{'command':<{width}}  {'median':>6}  {'min':>6}  {'max':>6}  {'n':>3}")
    for label in ORDER:
        v = results[label]
        print(f"{label:<{width}}  {statistics.median(v):>6.0f}  {min(v):>6.0f}  {max(v):>6.0f}  {len(v):>3}")


if __name__ == "__main__":
    main()
