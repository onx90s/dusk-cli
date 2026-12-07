#!/usr/bin/env python3
"""Compare Dusk CLI memory on Linux without using any existing Pi config.

Pass one explicit executable path for a baseline, or two to compare. For a
managed TS install, use the installed release's node_modules/.bin/pi directly:
its outer launcher enables managed-install staging cleanup even with --offline.
If Node is outside the system PATH, pass its bin directory via --path.

Each launch gets new synthetic settings, home/XDG directories, and cwd. This
measures stock offline startup and an empty editor. Use --resume-mib 52 to add
an isolated synthetic JSONL with large tool results and a compacted branch.
It does not measure a configured installation, a provider request, or cold IO.
"""

import argparse
from contextlib import contextmanager
import ctypes
import errno
import fcntl
import json
import math
import os
from pathlib import Path
import pty
import re
import select
import shlex
import signal
import statistics
import struct
import sys
import tempfile
import termios
import time


OFFLINE_FLAGS = ("--offline", "--no-mcp")
FLAGS = (*OFFLINE_FLAGS, "--no-session")
RESUME_MARKER = b"PI_BENCH_RESUME_MARKER_6B97"
TERM = "xterm-256color"
ROWS, COLS = 30, 100
OUTPUT_LIMIT = 256 * 1024
CLEANUP_TIMEOUT = 3.0
BEGIN_FRAME, END_FRAME = b"\x1b[?2026h", b"\x1b[?2026l"
ANSI = re.compile(rb"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\))")
SETTINGS = {
    "theme": "dark",
    "tuiMode": "regular",
    "quietStartup": False,
    "showHardwareCursor": False,
    "enableInstallTelemetry": False,
    "shareAnalytics": False,
    # A synthetic already-seen version avoids a first-run changelog/telemetry path.
    "lastChangelogVersion": "9999.0.0",
}


class BenchmarkError(Exception):
    pass


class Interrupted(Exception):
    pass


stop_signal = None


def request_stop(signum, _frame):
    # Defer interruption so spawn can record the PID and cleanup can always reap it.
    global stop_signal
    stop_signal = signum


def check_stop():
    if stop_signal is not None:
        raise Interrupted(stop_signal)


def executable(value):
    if "/" not in value:
        raise argparse.ArgumentTypeError("give an explicit executable path, not a command name")
    path = os.path.abspath(os.path.expanduser(value))
    if not os.path.isfile(path) or not os.access(path, os.X_OK):
        raise argparse.ArgumentTypeError(f"not an executable file: {path}")
    with open(path, "rb") as handle:
        header = handle.read(8192)
    if header.startswith(b"#!") and b"PI_MANAGED_INSTALL_ROOT" in header:
        raise argparse.ArgumentTypeError(
            "use the managed release's node_modules/.bin/pi, not its outer launcher"
        )
    return path


def search_path(value):
    if not all(os.path.isabs(part) for part in value.split(os.pathsep)):
        raise argparse.ArgumentTypeError("PATH entries must be absolute directories")
    return value


def scratch(root, path):
    cwd = root / "work"
    env_dirs = {
        "HOME": root / "home",
        "XDG_CONFIG_HOME": root / "config",
        "XDG_DATA_HOME": root / "data",
        "XDG_STATE_HOME": root / "state",
        "XDG_CACHE_HOME": root / "cache",
        "XDG_RUNTIME_DIR": root / "runtime",
        "XDG_CONFIG_DIRS": root / "config-dirs",
        "XDG_DATA_DIRS": root / "data-dirs",
        "TMPDIR": root / "tmp",
        "PI_CODING_AGENT_DIR": root / "agent",
    }
    for directory in (cwd, *env_dirs.values()):
        directory.mkdir(mode=0o700)
    (env_dirs["PI_CODING_AGENT_DIR"] / "settings.json").write_text(
        json.dumps(SETTINGS) + "\n", encoding="utf-8"
    )
    env = {key: str(directory) for key, directory in env_dirs.items()}
    env.update(
        PATH=path, TERM=TERM, LANG="C.UTF-8", LC_ALL="C.UTF-8", TZ="UTC",
        PI_OFFLINE="1", PI_SKIP_VERSION_CHECK="1", PI_TELEMETRY="0",
        GIT_CONFIG_NOSYSTEM="1", GIT_CONFIG_GLOBAL="/dev/null", GIT_CEILING_DIRECTORIES=str(root),
    )
    return cwd, env


def enable_subreaper():
    # Adopt orphaned descendants, including children that create a new session.
    prctl = ctypes.CDLL(None, use_errno=True).prctl
    prctl.argtypes = [ctypes.c_int] + [ctypes.c_ulong] * 4
    if prctl(36, 1, 0, 0, 0) != 0:  # PR_SET_CHILD_SUBREAPER
        error = ctypes.get_errno()
        raise OSError(error, os.strerror(error))


def exited(pid):
    return os.waitid(os.P_PID, pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is not None


def reap(pid):
    """Kill the process group before releasing its leader PID, then reap all children."""
    deadline = time.monotonic() + CLEANUP_TIMEOUT
    try:
        os.killpg(pid, signal.SIGKILL)
    except ProcessLookupError:
        pass
    result = None
    while True:
        try:
            child, status, usage = os.wait4(-1, os.WNOHANG)
        except ChildProcessError:
            if result is None:
                raise BenchmarkError("missing wait4 result for the benchmark process") from None
            return result
        if child == pid:
            result = (os.waitstatus_to_exitcode(status), usage.ru_maxrss)
        if child == 0:
            for adopted in Path(f"/proc/self/task/{os.getpid()}/children").read_text().split():
                try:
                    os.kill(int(adopted), signal.SIGKILL)
                except ProcessLookupError:
                    pass
            time.sleep(0.01)
        if time.monotonic() >= deadline:
            raise BenchmarkError("timed out reaping the benchmark process tree")


@contextmanager
def launch(argv, cwd, env, tty):
    pid = None
    result = []
    if tty:
        reader, writer = pty.openpty()
    else:
        reader, writer = os.pipe()
    try:
        os.set_blocking(reader, False)
        if tty:
            fcntl.ioctl(writer, termios.TIOCSWINSZ, struct.pack("HHHH", ROWS, COLS, 0, 0))
            # Open the slave after setsid so it becomes the child's controlling tty.
            actions = [(os.POSIX_SPAWN_OPEN, 0, os.ttyname(writer), os.O_RDWR, 0)]
            actions.extend((os.POSIX_SPAWN_DUP2, 0, fd) for fd in (1, 2))
        else:
            actions = [(os.POSIX_SPAWN_OPEN, 0, "/dev/null", os.O_RDONLY, 0)]
            actions.extend((os.POSIX_SPAWN_DUP2, writer, fd) for fd in (1, 2))
        # Neither the forked Python interpreter nor a timed shell wraps the target.
        # This script is single-threaded; only the spawn temporarily changes our cwd.
        original = os.getcwd()
        try:
            os.chdir(cwd)
            pid = os.posix_spawn(
                argv[0], argv, env, file_actions=actions, setsid=True,
                setsigdef=(signal.SIGPIPE, signal.SIGXFSZ),
            )
        finally:
            os.chdir(original)
        os.close(writer)
        writer = None
        yield pid, reader, result
    finally:
        try:
            if pid is not None:
                result.extend(reap(pid))
        finally:
            os.close(reader)
            if writer is not None:
                os.close(writer)


def read_output(fd, tty):
    try:
        return os.read(fd, 65536)
    except OSError as error:
        if tty and error.errno == errno.EIO:
            return b""  # Linux PTY master EOF
        if error.errno == errno.EAGAIN:
            return None
        raise


def process_tree(pid):
    # The script is single-threaded and has exactly one active launch. Include
    # descendants reparented to the subreaper as well as the target's direct tree.
    children = {}
    for directory in Path("/proc").iterdir():
        if not directory.name.isdecimal():
            continue
        try:
            stat = (directory / "stat").read_bytes().rsplit(b")", 1)[1].split()
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            continue
        children.setdefault(int(stat[1]), []).append((int(directory.name), int(stat[19]), stat[0]))
    tree = {}
    pending = [os.getpid()]
    while pending:
        for child, start, state in children.get(pending.pop(), ()):
            if child not in tree:
                tree[child] = (start, state in (b"Z", b"X"))
                pending.append(child)
    living = {child: start for child, (start, dead) in tree.items() if not dead}
    return living if pid in living else {}


def tree_memory(pid):
    tree = process_tree(pid)
    if not tree:
        return None
    rss = pss = 0
    for child in tree:
        try:
            stats = Path(f"/proc/{child}/smaps_rollup").read_bytes()
        except (FileNotFoundError, ProcessLookupError):
            return None  # Retry a snapshot if a descendant exits during the walk.
        except PermissionError as error:
            raise BenchmarkError(f"cannot read /proc/{child}/smaps_rollup: {error.strerror}") from None
        fields = {key: line.split()[0] for key, _, line in (
            entry.partition(b":") for entry in stats.splitlines()
        ) if key in (b"Rss", b"Pss")}
        if set(fields) != {b"Rss", b"Pss"}:
            return None
        rss += int(fields[b"Rss"])
        pss += int(fields[b"Pss"])
    return (rss, pss, len(tree)) if tree == process_tree(pid) else None


def visible_frame(output):
    start = output.find(BEGIN_FRAME)
    while start != -1:
        end = output.find(END_FRAME, start + len(BEGIN_FRAME))
        if end == -1:
            return False
        if ANSI.sub(b"", output[start + len(BEGIN_FRAME):end]).strip():
            return True
        start = output.find(BEGIN_FRAME, end + len(END_FRAME))
    return False


def output_tail(output):
    return repr(ANSI.sub(b"", output).decode("utf-8", "replace")[-240:])


def run(binary, action, args):
    check_stop()
    tty = action == "idle"
    argv = (binary, *FLAGS) if tty else (binary, f"--{action}", *FLAGS)
    with tempfile.TemporaryDirectory(prefix="pi-memory-", dir="/tmp") as tmp:
        cwd, env = scratch(Path(tmp), args.path)
        with launch(argv, cwd, env, tty) as (pid, reader, result):
            deadline = time.monotonic() + args.timeout
            output = bytearray()
            rendered = eof = False
            last_output = 0.0
            sample = None
            while time.monotonic() < deadline:
                check_stop()
                ready, _, _ = select.select([] if eof else [reader], [], [], 0.02)
                if ready:
                    chunk = read_output(reader, tty)
                    if chunk == b"":
                        eof = True
                    elif chunk:
                        output.extend(chunk)
                        last_output = time.monotonic()
                        if len(output) > OUTPUT_LIMIT:
                            raise BenchmarkError(f"output exceeded {OUTPUT_LIMIT} bytes")
                        if tty and not rendered:
                            rendered = visible_frame(output)
                if exited(pid):
                    if tty:
                        raise BenchmarkError(f"TUI exited before idle sampling; output tail: {output_tail(output)}")
                    # The child can write between the timed readiness check and waitid.
                    if eof or not select.select([reader], [], [], 0)[0]:
                        break
                if tty and eof:
                    raise BenchmarkError(f"TUI closed its PTY before idle sampling; output tail: {output_tail(output)}")
                if tty and rendered and time.monotonic() - last_output >= args.settle:
                    sample = tree_memory(pid)
                    if (sample is not None and time.monotonic() < deadline and not exited(pid)
                            and not select.select([reader], [], [], 0)[0]):
                        break
            else:
                stage = "quiescent process-tree sample" if rendered else "rendered TUI frame" if tty else "exit"
                raise BenchmarkError(f"timed out waiting for {stage}; output tail: {output_tail(output)}")
        check_stop()
        status, peak = result
        if tty:
            return sample
        if status != 0:
            raise BenchmarkError(f"exit {status}; output tail: {output_tail(output)}")
        return peak, bytes(output)


def write_resume_fixture(path, cwd, target_mib):
    timestamp = "2026-01-02T03:04:05.678Z"
    millis = 1767323045678
    target = target_mib * 1024 * 1024
    # Cap each result so a larger file does not imply a larger maximum JSONL line.
    count = max(1, math.ceil(target / (416 * 1024)))
    unit = "0123456789 sample tool output "
    per_result = target // count
    payload = (unit * math.ceil(per_result / len(unit)))[:per_result]
    usage = {"input": 20, "output": 20, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 40,
             "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}}
    with path.open("w", encoding="utf-8", newline="\n") as out:
        def write(entry):
            out.write(json.dumps(entry, separators=(",", ":")) + "\n")

        write({"type": "session", "version": 3, "id": "0199a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b",
               "timestamp": timestamp, "cwd": str(cwd)})
        parent = None
        next_id = 0

        def entry(kind, **fields):
            nonlocal parent, next_id
            next_id += 1
            eid = f"{next_id:08x}"
            write(dict(type=kind, id=eid, parentId=parent, timestamp=timestamp, **fields))
            parent = eid
            return eid

        def message(role, content, **fields):
            return entry("message", message=dict(role=role, content=content, timestamp=millis, **fields))

        for index in range(count):
            call_id = f"call_{index}"
            message("user", f"Synthetic request {index}")
            message("assistant", [dict(type="toolCall", id=call_id, name="bash", arguments={"command": "printf sample"})],
                    api="anthropic-messages", provider="anthropic", model="claude-sonnet-4-5",
                    usage=usage, stopReason="toolUse")
            message("toolResult", [dict(type="text", text=payload)], toolCallId=call_id, toolName="bash", isError=False)
        fork = parent
        message("user", "An inactive branch")
        parent = fork
        kept = message("user", "The active branch")
        entry("compaction", summary="Synthetic compacted summary.", firstKeptEntryId=kept, tokensBefore=2_000_000)
        message("user", RESUME_MARKER.decode("ascii"))
    return path.stat().st_size


def run_resume(binary, args):
    check_stop()
    with tempfile.TemporaryDirectory(prefix="pi-memory-resume-", dir="/tmp") as tmp:
        root = Path(tmp)
        cwd, env = scratch(root, args.path)
        session = root / "resume.jsonl"
        fixture_bytes = write_resume_fixture(session, cwd, args.resume_mib)
        argv = (binary, *OFFLINE_FLAGS, "--session", str(session))
        start = time.monotonic()
        output = bytearray()
        marker_at = last_output = None
        with launch(argv, cwd, env, True) as (pid, reader, result):
            while time.monotonic() - start < args.timeout:
                check_stop()
                ready, _, _ = select.select([reader], [], [], 0.02)
                if ready:
                    chunk = read_output(reader, True)
                    if chunk == b"":
                        raise BenchmarkError(f"resume closed its PTY: {output_tail(output)}")
                    if chunk:
                        last_output = time.monotonic()
                        output.extend(chunk)
                        if marker_at is None:
                            marker = output.find(RESUME_MARKER)
                            if marker >= 0 and output.find(END_FRAME, marker + len(RESUME_MARKER)) >= 0:
                                marker_at = last_output
                        if len(output) > OUTPUT_LIMIT:
                            del output[:-OUTPUT_LIMIT]
                if exited(pid):
                    raise BenchmarkError(f"resume exited before sampling: {output_tail(output)}")
                if marker_at is not None and time.monotonic() - last_output >= args.settle:
                    sample = tree_memory(pid)
                    if sample is not None and not select.select([reader], [], [], 0)[0]:
                        break
            else:
                stage = "idle sample" if marker_at is not None else "rendered session marker"
                raise BenchmarkError(f"timed out waiting for resume {stage}: {output_tail(output)}")
        check_stop()
        _, peak_rss = result
        rss, pss, _ = sample
        return (fixture_bytes, round((marker_at - start) * 1000, 2), peak_rss, rss, pss)


def verify_help(output, resume=False):
    text = ANSI.sub(b"", output)
    for flag in (*FLAGS, "--session") if resume else FLAGS:
        pattern = rb"^\s*(?:-[\w?]+,? +)?" + flag.encode() + rb"(?=\s|,|=|$)"
        if not re.search(pattern, text, re.MULTILINE):
            raise BenchmarkError(f"expected {flag} in --help; no version or TUI runs started for this executable")


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("baseline", type=executable, help="explicit path to the baseline executable")
    parser.add_argument("candidate", type=executable, nargs="?", help="explicit path to the comparison executable")
    parser.add_argument("--repeats", type=int, default=5, help="fresh launches per workload per executable (default: 5)")
    parser.add_argument("--timeout", type=float, default=20, help="deadline in seconds per run (default: 20)")
    parser.add_argument("--settle", type=float, default=2, help="PTY silence after a rendered frame, in seconds (default: 2)")
    parser.add_argument("--path", type=search_path, default="/usr/local/bin:/usr/bin:/bin", help="explicit child PATH")
    parser.add_argument("--resume-mib", type=int, metavar="MIB", default=0,
                        help="also resume a synthetic compacted JSONL (0 disables it; max 512 MiB of payload)")
    args = parser.parse_args()
    if not 0 <= args.resume_mib <= 512:
        parser.error("--resume-mib must be between 0 and 512")
    if sys.platform != "linux" or not Path("/proc/self/smaps_rollup").is_file():
        parser.error("Linux with procfs smaps_rollup is required")
    if args.repeats < 2 or not (0 < args.settle < args.timeout and math.isfinite(args.timeout)):
        parser.error("require repeats >= 2 and finite timeout > settle > 0")
    enable_subreaper()
    for signum in (signal.SIGINT, signal.SIGTERM):
        signal.signal(signum, request_stop)
    binaries = [binary for binary in (args.baseline, args.candidate) if binary]
    workloads = ("version", "help", "idle", "resume") if args.resume_mib else ("version", "help", "idle")
    records = {action: [[] for _ in binaries] for action in workloads}
    versions = [None] * len(binaries)
    print("Scope: clean offline baseline; no custom extensions, credentials, or real session history.", flush=True)
    if args.resume_mib:
        print(f"Resume: {args.resume_mib} MiB of synthetic tool-result payload plus JSONL overhead; "
              "freshly written (cache not cold). Marker latency is not input latency.", flush=True)
    print(f"Linux {os.uname().release}; TERM={TERM}; PTY={COLS}x{ROWS}; repeats={args.repeats}; "
          f"settle={args.settle:g}s; timeout={args.timeout:g}s; PATH={args.path}", flush=True)
    for index, binary in enumerate(binaries):
        try:
            verify_help(run(binary, "help", args)[1], args.resume_mib != 0)
        except (BenchmarkError, OSError) as error:
            raise BenchmarkError(f"{binary} help/flag verification: {error}") from None
        print(f"[{index + 1}] verified {shlex.join(FLAGS)}", flush=True)
        for action in workloads:
            if action == "resume":
                argv = (binary, *OFFLINE_FLAGS, "--session", "<synthetic JSONL>")
            else:
                argv = (binary, *FLAGS) if action == "idle" else (binary, f"--{action}", *FLAGS)
            print(f"[{index + 1}] {action}: {shlex.join(argv)}", flush=True)
    for action in workloads:
        for repeat in range(args.repeats):
            order = range(len(binaries))
            for index in reversed(order) if repeat % 2 else order:
                binary = binaries[index]
                try:
                    result = run_resume(binary, args) if action == "resume" else run(binary, action, args)
                    if action == "version":
                        version = result[1].decode("utf-8", "replace").strip()
                        if not version or (versions[index] is not None and versions[index] != version):
                            raise BenchmarkError(f"missing or inconsistent --version output: {version!r}")
                        versions[index] = version
                    records[action][index].append(result if action in ("idle", "resume") else result[0])
                except (BenchmarkError, OSError) as error:
                    raise BenchmarkError(f"{binary} {action} run {repeat + 1}: {error}") from None
    print("\nMemory in KiB (median; raw samples). Peak is fresh wait4 ru_maxrss, not a tree sum.")
    print("Idle sums /proc smaps_rollup across the live tree; PSS apportions shared pages.")
    for index, version in enumerate(versions):
        print(f"\n[{index + 1}] version: {version!r}")
        for action in ("version", "help"):
            values = records[action][index]
            print(f"  {action:7} peak RSS {statistics.median(values):g}; {values}")
        for label, values in zip(("RSS", "PSS", "processes"), zip(*records["idle"][index])):
            print(f"  idle    {label:8} {statistics.median(values):g}; {list(values)}")
        if args.resume_mib:
            labels = ("fixture bytes", "marker ms", "peak RSS KiB", "idle RSS KiB", "idle PSS KiB")
            for label, values in zip(labels, zip(*records["resume"][index])):
                p95 = f"; p95 {sorted(values)[math.ceil(len(values) * 0.95) - 1]:g}" if len(values) >= 20 else ""
                print(f"  resume  {label:13} median {statistics.median(values):g}{p95}; {list(values)}")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (BenchmarkError, OSError, NotImplementedError) as error:
        sys.exit(f"benchmark: {error}")
    except Interrupted as error:
        sys.exit(128 + error.args[0])
    except KeyboardInterrupt:
        sys.exit(130)
