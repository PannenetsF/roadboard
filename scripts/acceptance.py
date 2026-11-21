#!/usr/bin/env python3
"""Black-box Roadboard acceptance with real, disposable Herdr/Projects runtimes.

Activate the required Python environment first on the local Mac, then run
acceptance.sh (PYTHON overrides its default python3 interpreter).
Only the model CLI and Obsidian-presence probe are doubles. A disposable carrier
session owns the outer pane; no command addresses the caller's/default session.
The legacy-identity fixture changes one isolated SQLite row while its daemon is
stopped. All other observations use CLI, terminal output, and delivered bytes.
Evidence survives cleanup; runtime HOME, sockets, panes, sessions, and daemons do
not. SIGINT/SIGTERM also enter cleanup (SIGKILL cannot be handled).
"""

import argparse
import fcntl
import hashlib
import json
import os
from pathlib import Path
import pty
import re
import select
import shlex
import shutil
import signal
import socket
import sqlite3
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time
import traceback
import unicodedata
import uuid


PROJECT = "acceptance-alpha"
CAPABILITY = "coordinator_sessions_v2"
COMMENT = "ACCEPTANCE deterministic direct comment"
SUMMARY = "ACCEPTANCE deterministic direct completion"
CASES = [
    "cold_named_session_handoff",
    "repeated_fresh_sessions_history",
    "preview_has_no_side_effects",
    "exact_historical_focus_without_resend",
    "tui_chooser_cancel_and_historical_selection",
    "restart_persistence",
    "unknown_project_and_foreign_history_protection",
    "direct_dispatch_comment_done",
    "replacement_identity_fails_closed",
    "legacy_missing_identity_fails_closed",
    "completed_task_and_gone_coordinator",
    "watcher_does_not_dispatch",
    "mixed_version_early_actionable_errors",
]

AGENT = r'''
import json
import os
from pathlib import Path
import select
import subprocess
import sys
import termios
import tty
import uuid

if "--version" in sys.argv or "--help" in sys.argv:
    print("Claude Code 2.0.0 (Roadboard deterministic acceptance double; NO MODEL)")
    raise SystemExit(0)

root = Path(os.environ["RB_ACCEPTANCE_ROOT"])
pane = os.environ["HERDR_PANE_ID"]
identity = str(uuid.uuid4())
log = root / "agent-events" / (pane.replace(":", "-") + ".ndjson")
socket_path = Path(os.environ["HERDR_SOCKET_PATH"])
if not socket_path.resolve().is_relative_to(root.resolve()):
    raise SystemExit("REFUSED: agent socket is outside acceptance root")

def record(event, **fields):
    with log.open("a") as stream:
        stream.write(json.dumps({"event": event, "pane": pane,
                                 "session": identity, **fields}) + "\n")

def state(value):
    result = subprocess.run(
        [os.environ["HERDR_BIN"], "pane", "report-agent", pane,
         "--source", "herdr:claude", "--agent", "claude", "--state", value,
         "--agent-session-id", identity],
        capture_output=True, text=True, timeout=8,
    )
    record("state", state=value, code=result.returncode,
           stdout=result.stdout, stderr=result.stderr)
    if result.returncode:
        raise RuntimeError("official session report rejected")

record("start", argv=sys.argv, cwd=os.getcwd(), pid=os.getpid(),
       run=os.environ.get("ROADBOARD_RUN_ID"), socket=str(socket_path))
original_terminal = termios.tcgetattr(sys.stdin.fileno())
try:
    tty.setraw(sys.stdin.fileno())
    state("idle")
    print("DETERMINISTIC ACCEPTANCE AGENT - NO MODEL\r\n❯ ", flush=True)
    pending = b""
    reported = False
    while True:
        if select.select([sys.stdin], [], [], 0.05)[0]:
            chunk = os.read(sys.stdin.fileno(), 65536)
            if not chunk or b"\x03" in chunk:
                break
            record("bytes", text=chunk.decode(errors="replace"))
            pending += chunk
        if pending.endswith(b"\r"):
            text = pending.rstrip(b"\r").decode(errors="replace")
            pending = b""
            record("input", text=text)
            state("working")
            if os.environ.get("ROADBOARD_RUN_ID") and not reported:
                for arguments in [
                    ["comment", "ACCEPTANCE deterministic direct comment"],
                    ["done", "--outcome", "ok", "--summary",
                     "ACCEPTANCE deterministic direct completion"],
                ]:
                    result = subprocess.run(
                        [os.environ["RB_ACCEPTANCE_BINARY"], *arguments],
                        capture_output=True, text=True, timeout=12,
                    )
                    record("report", arguments=arguments, code=result.returncode,
                           stdout=result.stdout, stderr=result.stderr)
                reported = True
            state("idle")
            print("\r\nPROMPT CAPTURED\r\n❯ ", flush=True)
finally:
    record("exit")
    termios.tcsetattr(sys.stdin.fileno(), termios.TCSANOW, original_terminal)
'''


def require(condition, message):
    if not condition:
        raise AssertionError(message)


def json_data(result):
    require(result.returncode == 0, result.stderr or result.stdout)
    value = json.loads(result.stdout)
    require(not isinstance(value, dict) or "error" not in value, repr(value))
    return value


def wait_for(predicate, description, timeout=15):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        value = predicate()
        if value:
            return value
        time.sleep(0.1)
    raise AssertionError(f"Timed out waiting for {description} ({timeout}s)")


def executable(value):
    candidate = Path(value).expanduser().absolute()
    if not candidate.is_file() or not os.access(candidate, os.X_OK):
        raise argparse.ArgumentTypeError(f"not an executable file: {candidate}")
    return candidate


def sha256(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def terminal_screen(output, rows=40, columns=120):
    """Replay cursor-addressed Ratatui output; stripping ANSI loses unchanged cells."""
    cells = [[" "] * columns for _ in range(rows)]
    row, column, saved = 0, 0, (0, 0)
    offset = 0
    while offset < len(output):
        character = output[offset]
        if character == "\x1b":
            control = re.match(r"\x1b\[([0-?]*)([ -/]*)([@-~])", output[offset:])
            if control:
                parameters, _, verb = control.groups()
                offset += len(control[0])
                if parameters.startswith("?"):
                    continue
                values = [int(value) if value.isdigit() else 0 for value in parameters.split(";")]
                count = values[0] or 1
                if verb in ["H", "f"]:
                    row = min(rows - 1, count - 1)
                    column = min(columns - 1, (values[1] or 1) - 1 if len(values) > 1 else 0)
                elif verb == "A":
                    row = max(0, row - count)
                elif verb == "B":
                    row = min(rows - 1, row + count)
                elif verb == "C":
                    column = min(columns - 1, column + count)
                elif verb == "D":
                    column = max(0, column - count)
                elif verb == "G":
                    column = min(columns - 1, count - 1)
                elif verb == "d":
                    row = min(rows - 1, count - 1)
                elif verb == "J":
                    position = row * columns + column
                    for line in range(rows):
                        for cell in range(columns):
                            index = line * columns + cell
                            if values[0] == 2 or (values[0] == 0 and index >= position) or (values[0] == 1 and index <= position):
                                cells[line][cell] = " "
                elif verb == "K":
                    start = column if values[0] == 0 else 0
                    end = column + 1 if values[0] == 1 else columns
                    cells[row][start:end] = [" "] * (end - start)
                elif verb == "s":
                    saved = row, column
                elif verb == "u":
                    row, column = saved
                continue
            string_control = re.match(r"\x1b\].*?(?:\x07|\x1b\\)", output[offset:], re.DOTALL)
            if string_control:
                offset += len(string_control[0])
                continue
            if output[offset:offset + 2] == "\x1b7":
                saved = row, column
            elif output[offset:offset + 2] == "\x1b8":
                row, column = saved
            elif output[offset:offset + 2] in ["\x1b[", "\x1b]"]:
                break
            offset += 2
            continue
        offset += 1
        if character == "\r":
            column = 0
        elif character == "\n":
            row = min(rows - 1, row + 1)
        elif character == "\b":
            column = max(0, column - 1)
        elif character >= " " and character != "\x7f":
            if unicodedata.combining(character):
                if column:
                    cells[row][column - 1] += character
                continue
            if column >= columns:
                row, column = min(rows - 1, row + 1), 0
            width = 2 if unicodedata.east_asian_width(character) in ["W", "F"] else 1
            cells[row][column] = character
            if width == 2 and column + 1 < columns:
                cells[row][column + 1] = ""
            column += width
    return "\n".join("".join(line).rstrip() for line in cells)


class Terminal:
    def __init__(self, argv, environment, cwd, evidence):
        self.master, slave = pty.openpty()
        fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))
        self.output = bytearray()
        self.lock = threading.Lock()
        self.closed = threading.Event()
        self.evidence = evidence
        try:
            child = [sys.executable, "-c",
                     "import fcntl, os, sys, termios; "
                     "fcntl.ioctl(0, termios.TIOCSCTTY, 0); "
                     "os.execvpe(sys.argv[1], sys.argv[1:], os.environ)", *argv]
            self.process = subprocess.Popen(
                child, stdin=slave, stdout=slave, stderr=slave,
                env=environment, cwd=cwd, start_new_session=True,
            )
        except BaseException:
            os.close(self.master)
            raise
        finally:
            os.close(slave)
        self.reader = threading.Thread(target=self.read, daemon=True)
        self.reader.start()

    def read(self):
        with self.evidence.open("wb") as stream:
            while not self.closed.is_set():
                if not select.select([self.master], [], [], 0.1)[0]:
                    continue
                try:
                    chunk = os.read(self.master, 65536)
                except OSError:
                    break
                if not chunk:
                    break
                stream.write(chunk)
                stream.flush()
                with self.lock:
                    self.output.extend(chunk)

    def text(self):
        with self.lock:
            output = bytes(self.output)
        return terminal_screen(output.decode(errors="replace"))

    def send(self, keys):
        require(self.process.poll() is None, f"terminal exited: {self.evidence}")
        os.write(self.master, keys)

    def close(self):
        if self.process.poll() is None:
            self.process.terminate()
            try:
                self.process.wait(timeout=5)
            except subprocess.TimeoutExpired:
                self.process.kill()
        self.process.wait(timeout=5)
        self.closed.set()
        self.reader.join(timeout=2)
        os.close(self.master)


class RecordingProxy:
    """Transparent socket recorder, not a daemon or a protocol-response double."""

    def __init__(self, path, upstream):
        self.path = path
        self.upstream = upstream
        self.requests = []
        self.errors = []
        self.stopping = threading.Event()
        self.listener = socket.socket(socket.AF_UNIX)
        self.listener.bind(str(path))
        self.listener.listen()
        self.listener.settimeout(0.1)
        self.thread = threading.Thread(target=self.run, daemon=True)
        self.thread.start()

    def run(self):
        while not self.stopping.is_set():
            try:
                downstream, _ = self.listener.accept()
            except TimeoutError:
                continue
            except OSError:
                break
            try:
                with downstream, socket.socket(socket.AF_UNIX) as upstream:
                    upstream.connect(str(self.upstream))
                    pending = b""
                    connected = True
                    while connected and not self.stopping.is_set():
                        for source in select.select([downstream, upstream], [], [], 0.1)[0]:
                            chunk = source.recv(65536)
                            if not chunk:
                                connected = False
                                break
                            if source is downstream:
                                pending += chunk
                                while b"\n" in pending:
                                    line, pending = pending.split(b"\n", 1)
                                    self.requests.append(json.loads(line))
                            destination = upstream if source is downstream else downstream
                            destination.sendall(chunk)
            except (OSError, ValueError) as error:
                self.errors.append(str(error))

    def close(self):
        self.stopping.set()
        self.thread.join(timeout=2)
        self.listener.close()
        self.path.unlink(missing_ok=True)


class Acceptance:
    def __init__(self, arguments):
        self.arguments = arguments
        self.root = Path(tempfile.mkdtemp(prefix="rbacc-", dir="/var/tmp"))
        self.evidence = arguments.evidence_dir or Path(
            tempfile.mkdtemp(prefix="rbacc-evidence-", dir="/var/tmp")
        )
        if arguments.evidence_dir:
            self.evidence.mkdir(parents=True, exist_ok=False)
        self.session = "rbac-" + uuid.uuid4().hex[:8]
        self.carrier = self.session + "-outer"
        self.binary = arguments.roadboard
        self.binary_hash = None
        self.herdr = arguments.herdr
        self.projects = arguments.projects
        self.outer = None
        self.nested_launched = False
        self.carrier_terminal = None
        self.started_sessions = []
        self.daemons = {}
        self.results = []
        self.cleanup_errors = []
        self.environ = {}
        self.first = None
        self.latest = None
        self.project_created = False
        self.roadmap = self.root / "vault/work/roadmap.md"
        self.config = self.root / "c/herdr/config.toml"
        self.socket = None

    def save(self, filename, value):
        (self.evidence / filename).write_text(json.dumps(value, indent=2, ensure_ascii=False) + "\n")

    def command(self, executable_path, *arguments, environment=None, timeout=25):
        argv = [str(executable_path), *map(str, arguments)]
        environment = self.environ if environment is None else environment
        started = time.monotonic()
        try:
            result = subprocess.run(
                argv, env=environment, cwd=self.root, capture_output=True,
                text=True, timeout=timeout,
            )
        except subprocess.TimeoutExpired as error:
            result = subprocess.CompletedProcess(argv, 124,
                (error.stdout or b"").decode(errors="replace")
                if isinstance(error.stdout, bytes) else error.stdout or "",
                f"acceptance command timed out after {timeout}s")
        event = {"argv": argv, "returncode": result.returncode,
                 "seconds": round(time.monotonic() - started, 4),
                 "stdout": result.stdout, "stderr": result.stderr,
                 "HOME": environment.get("HOME"),
                 "HERDR_SESSION": environment.get("HERDR_SESSION"),
                 "HERDR_SOCKET_PATH": environment.get("HERDR_SOCKET_PATH"),
                 "ROADBOARD_SOCKET": environment.get("ROADBOARD_SOCKET"),
                 "XDG_DATA_HOME": environment.get("XDG_DATA_HOME")}
        with (self.evidence / "commands.ndjson").open("a") as stream:
            stream.write(json.dumps(event) + "\n")
        return result

    def herdr_env(self, session):
        require(session in [self.session, self.carrier], "unowned session refused")
        return {**self.environ, "HERDR_SESSION": session}

    def hc(self, *arguments, session=None, timeout=15):
        environment = self.herdr_env(session or self.session)
        for key in ["HERDR_SOCKET_PATH", "HERDR_CLIENT_SOCKET_PATH",
                    "HERDR_WORKSPACE_ID", "HERDR_TAB_ID", "HERDR_PANE_ID"]:
            environment.pop(key, None)
        return self.command(self.herdr, *arguments, environment=environment, timeout=timeout)

    def hp(self, *arguments, timeout=25):
        return self.command(self.projects, "--root", self.root / "projects",
                            *arguments, timeout=timeout)

    def rb(self, *arguments, timeout=25):
        return self.command(self.binary, *arguments, timeout=timeout)

    def panes(self, session=None):
        return json_data(self.hc("pane", "list", session=session))["result"]["panes"]

    def history(self, node="r1"):
        return json_data(self.rb("handoffs", node))

    def events(self, event=None):
        records = []
        for filename in sorted((self.root / "agent-events").glob("*.ndjson")):
            for line in filename.read_text().splitlines():
                record = json.loads(line)
                if event is None or record["event"] == event:
                    records.append(record)
        return records

    def snapshot(self):
        return {"panes": sorted(pane["pane_id"] for pane in self.panes()),
                "inputs": self.events("input"), "starts": self.events("start"),
                "focused": sorted(pane["pane_id"] for pane in self.panes() if pane.get("focused")),
                "roadmap": self.roadmap.read_text(), "history": self.history()}

    def unchanged(self, before, allow_focus=False):
        time.sleep(0.5)
        after = self.snapshot()
        if allow_focus:
            before = {key: value for key, value in before.items() if key != "focused"}
            after.pop("focused")
        require(before == after, f"unexpected side effect: before={before!r}, after={after!r}")

    def mark(self, node):
        lines = self.roadmap.read_text().splitlines()
        index = next(index for index, line in enumerate(lines) if line.strip() == "^" + node)
        return re.search(r"\[([ />!?x-])\]", lines[index - 1]).group(1)

    def case(self, name, function, depends=True, reason="prerequisite failed"):
        if not depends:
            result = {"name": name, "status": "SKIP", "reason": reason}
        else:
            started = time.monotonic()
            try:
                detail = function()
                result = {"name": name, "status": "PASS", "detail": detail}
            except Exception as error:
                result = {"name": name, "status": "FAIL", "error": str(error),
                          "traceback": traceback.format_exc()}
            result["seconds"] = round(time.monotonic() - started, 3)
        self.results.append(result)
        self.save("results.json", self.results)
        print(json.dumps(result, ensure_ascii=False), flush=True)
        return result["status"] == "PASS"

    def prepare(self):
        require(os.environ.get("HERDR_ENV") == "1", "run this harness from a Herdr pane")
        for directory in ["home", "c/herdr", "c/roadboard", "data", "state", "cache",
                          "runtime", "projects", "bin", "agent-events", "workspace", "vault/work"]:
            (self.root / directory).mkdir(parents=True, exist_ok=True)
        self.environ = {
            "HOME": str(self.root / "home"), "XDG_CONFIG_HOME": str(self.root / "c"),
            "XDG_DATA_HOME": str(self.root / "data"), "XDG_STATE_HOME": str(self.root / "state"),
            "XDG_CACHE_HOME": str(self.root / "cache"), "XDG_RUNTIME_DIR": str(self.root / "runtime"),
            "TMPDIR": str(self.root / "runtime"), "SHELL": "/bin/bash",
            "PATH": f"{self.root}/bin:/usr/bin:/bin:/usr/sbin:/sbin",
            "TERM": "xterm-256color", "LANG": "en_US.UTF-8", "PS1": "RB_ACCEPTANCE_SHELL> ",
            "HERDR_ENV": "1", "HERDR_CONFIG_PATH": str(self.config),
            "HERDR_BIN": str(self.herdr), "HERDR_PROJECTS_BIN": str(self.projects),
            "HERDR_PROJECTS_ROOT": str(self.root / "projects"), "HERDR_SESSION": self.session,
            "RB_ACCEPTANCE_ROOT": str(self.root), "RB_ACCEPTANCE_BINARY": str(self.binary),
            "ROADBOARD_PATH": str(self.roadmap),
        }
        self.config.write_text('''onboarding = false
[terminal]
default_shell = "/bin/bash"
shell_mode = "non_login"
[experimental]
allow_nested = true
[update]
version_check = false
manifest_check = false
[session]
resume_agents_on_restore = false
[ui.sound]
enabled = false
[ui.toast]
delivery = "off"
''')
        self.roadmap.write_text("# Acceptance\n\n## Test chain\n"
            "- [ ] Coordinator task\n  ^r1\n  - [ ] ACCEPTANCE child checklist\n    ^r2\n"
            "- [>] Direct task\n  ^r3\n- [ ] Protected task\n  ^r4\n")
        (self.root / "c/roadboard/config.toml").write_text(
            f"path = {json.dumps(str(self.roadmap))}\n"
            f"herdr_bin = {json.dumps(str(self.herdr))}\n"
            'obsidian_bin = "/nonexistent/roadboard-acceptance-obsidian"\n'
            '[dispatch]\nharness = "claude"\ndefault_timeout_minutes = 1\n'
            f"cwd = {json.dumps(str(self.root / 'workspace'))}\n")
        agent = self.root / "bin/claude"
        agent.write_text(f"#!{sys.executable}\n" + AGENT.lstrip())
        agent.chmod(0o700)
        probe = self.root / "bin/pgrep"
        probe.write_text("#!/bin/sh\nexit 1\n")
        probe.chmod(0o700)
        (self.root / "bin/herdr").symlink_to(self.herdr)
        (self.root / "bin/herdr-projects").symlink_to(self.projects)
        (self.root / "bin/roadboard").symlink_to(self.binary)
        herdr_version = self.command(self.herdr, "--version").stdout.strip()
        projects_version = self.command(self.projects, "--version").stdout.strip()
        require(herdr_version == "herdr 0.9.5", f"requires installed Herdr 0.9.5, got {herdr_version}")
        require(projects_version.startswith("herdr-projects 0.2."), projects_version)
        self.binary_hash = sha256(self.binary)
        self.save("metadata.json", {"root": str(self.root), "session": self.session,
            "carrier": self.carrier, "environment": self.environ,
            "binaries": {name: {"path": str(path), "sha256": sha256(path)}
                         for name, path in [("roadboard", self.binary), ("herdr", self.herdr),
                                            ("projects", self.projects)]},
            "herdr_version": herdr_version, "projects_version": projects_version,
            "legacy": str(self.arguments.legacy_roadboard) if self.arguments.legacy_roadboard else None,
            "limits": ["no real LLM", "no SSH", "no Obsidian", "no production deployment"]})
        for arguments in [("--help",), ("session",), ("pane",), ("agent",), ("config",)]:
            self.command(self.herdr, *arguments)
        for arguments in [("new", "--help"), ("open", "--help"), ("ticker", "--help")]:
            self.hp(*arguments)
        require(self.command(self.herdr, "config", "check").returncode == 0,
                "isolated Herdr config rejected")
        require(self.command(agent, "--version").returncode == 0, "model double unavailable")

    def sessions(self):
        return json_data(self.hc("session", "list", "--json"))["sessions"]

    def wait_session(self, name):
        def ready():
            response = self.hc("pane", "list", session=name)
            if response.returncode:
                return False
            return json_data(response)["result"]["panes"]
        panes = wait_for(ready, f"named session {name}")
        record = next(record for record in self.sessions() if record["name"] == name)
        require(record["running"] and not record["default"], repr(record))
        for key in ["socket_path", "session_dir"]:
            require(Path(record[key]).resolve().is_relative_to(self.root.resolve()), repr(record))
        self.save(f"session-{name}.json", record)
        return panes, record

    def start_runtime(self):
        self.started_sessions.append(self.carrier)
        self.carrier_terminal = Terminal(
            [str(self.herdr), "--session", self.carrier], self.herdr_env(self.carrier),
            self.root, self.evidence / "carrier.ansi",
        )
        panes, _ = self.wait_session(self.carrier)
        parent = panes[0]["pane_id"]
        created = json_data(self.hc("pane", "split", parent, "--direction", "right",
            "--no-focus", "--cwd", self.root, session=self.carrier))
        self.outer = created["result"]["pane"]["pane_id"]
        self.save("outer-pane.json", created)
        wait_for(lambda: "RB_ACCEPTANCE_SHELL>" in self.hc(
            "pane", "read", self.outer, session=self.carrier).stdout, "outer shell prompt")
        launch = self.root / "launch-session.sh"
        assignments = [f"{key}={value}" for key, value in self.environ.items()]
        launch.write_text("#!/bin/bash\n" + shlex.join(
            ["/usr/bin/env", "-i", *assignments, str(self.herdr), "--session", self.session])
            + "\nstatus=$?\nprintf '%s\\n' \"$status\" > "
            + shlex.quote(str(self.root / "nested-exit")) + '\nexit "$status"\n')
        self.started_sessions.append(self.session)
        self.nested_launched = True
        launched = self.hc("pane", "run", self.outer, shlex.join(["/bin/bash", str(launch)]),
                           session=self.carrier)
        require(launched.returncode == 0, f"nested launch rejected: {launched.stderr}")
        self.hc("pane", "read", self.outer, session=self.carrier)
        panes, record = self.wait_session(self.session)
        require(len(panes) == 1 and not panes[0].get("agent"), "new session must start with one shell")
        require(Path(panes[0]["cwd"]).resolve() == self.root.resolve(), repr(panes[0]))
        self.hc("pane", "process-info", "--pane", panes[0]["pane_id"])
        self.socket = record["socket_path"]
        self.environ["HERDR_SOCKET_PATH"] = self.socket
        self.start_daemon("current", self.binary, self.environ)
        self.project_created = True
        require(self.hp("new", PROJECT, "--goal", "isolated deterministic acceptance",
                        "--coordinator-profile", "claude", "--thread-profile", "claude").returncode == 0,
                "could not create isolated project")
        json_data(self.rb("desc", "r1", "ACCEPTANCE description 最新上下文"))

    def start_daemon(self, name, binary, environment):
        environment = dict(environment)
        log = (self.evidence / f"daemon-{name}-{time.time_ns()}.log").open("wb")
        try:
            process = subprocess.Popen([str(binary), "daemon", "run"], env=environment,
                cwd=self.root, stdin=subprocess.DEVNULL, stdout=log, stderr=log, start_new_session=True)
        finally:
            log.close()
        self.daemons[name] = (process, binary, environment)
        endpoint = Path(environment["XDG_DATA_HOME"]) / "roadboard/roadboard.sock"
        def ready():
            require(process.poll() is None, f"{name} daemon exited: {process.returncode}")
            try:
                with socket.socket(socket.AF_UNIX) as connection:
                    connection.connect(str(endpoint))
                return True
            except OSError:
                return False
        wait_for(ready, f"{name} daemon socket")
        json_data(self.command(binary, "show", environment=environment))

    def stop_daemon(self, name):
        process, binary, environment = self.daemons[name]
        if process.poll() is None:
            result = self.command(binary, "daemon", "stop", environment=environment, timeout=5)
            require(result.returncode == 0, f"daemon stop failed: {result.stderr}")
            process.wait(timeout=5)
        require(process.returncode == 0, f"{name} daemon exited abnormally: {process.returncode}")
        del self.daemons[name]

    def delivered(self, row):
        return wait_for(lambda: [record for record in self.events("input")
                                 if record["pane"] == row["pane_id"]], "prompt delivery")

    def cold_handoff(self):
        require(not (self.root / f"projects/{PROJECT}/.state/coordinator.json").exists(),
                "cold test accidentally bootstrapped a coordinator")
        require(not self.events("start") and self.history() == [], "cold test is not fresh")
        require(all(not record["running"] for record in self.sessions() if record["default"]),
                "an isolated default server must not be running")
        json_data(self.rb("handoff", "r1", "--project", PROJECT, "--note", "ACCEPTANCE first note"))
        history = self.history()
        require(len(history) == 1, repr(history))
        self.first = history[0]
        require(self.first["socket"] == self.socket and self.first["session_id"], repr(self.first))
        messages = self.delivered(self.first)
        require(len(messages) == 1 and len(self.events("input")) == 1, repr(messages))
        for expected in ["ACCEPTANCE description", "最新上下文", "ACCEPTANCE child checklist", "ACCEPTANCE first note"]:
            require(expected in messages[0]["text"], f"missing prompt content: {expected}")
        require(messages[0]["session"] == self.first["session_id"], "wrong native session persisted")
        require(self.mark("r1") == "/" and json_data(self.rb("runs", "r1")) == [],
                "handoff must mark started without creating a run")
        return self.first

    def repeat(self):
        prior = self.events("input")
        json_data(self.rb("handoff", "r1", "--project", PROJECT, "--note", "ACCEPTANCE second note"))
        history = self.history()
        require(len(history) == 2 and history[1] == self.first, repr(history))
        self.latest = history[0]
        require(self.latest["id"] > self.first["id"] and self.latest["pane_id"] != self.first["pane_id"], repr(history))
        require(self.latest["session_id"] and self.latest["session_id"] != self.first["session_id"], repr(history))
        self.delivered(self.latest)
        require(len(self.events("input")) == len(prior) + 1, "repeated handoff delivered more than once")
        require([record for record in self.events("input") if record["pane"] == self.first["pane_id"]]
                == [record for record in prior if record["pane"] == self.first["pane_id"]],
                "old coordinator received another prompt")
        require(json_data(self.rb("show"))["coordinator_handoffs"] == history, "tree omitted delivery history")
        return history

    def preview(self):
        before = self.snapshot()
        result = self.rb("preview", "r1", "--coordinator")
        require(result.returncode == 0 and "ACCEPTANCE description" in result.stdout, result.stderr)
        self.unchanged(before)

    def exact_focus(self):
        before = self.snapshot()
        json_data(self.rb("focus", "r1", "--handoff", self.first["id"]))
        require(any(pane["pane_id"] == self.first["pane_id"] and pane.get("focused")
                    for pane in self.panes()), "historic pane was not focused")
        self.unchanged(before, allow_focus=True)
        json_data(self.rb("focus", "r1"))
        require(any(pane["pane_id"] == self.latest["pane_id"] and pane.get("focused")
                    for pane in self.panes()), "latest pane was not focused")
        self.unchanged(before, allow_focus=True)

    def tui(self):
        before = self.snapshot()
        terminal = Terminal([str(self.binary), "pane"], self.environ, self.root, self.evidence / "tui.ansi")
        try:
            wait_for(lambda: "Coordinator task" in terminal.text(), "TUI initial tree")
            require("2 history" in terminal.text(), "TUI omitted durable history count")
            terminal.send(b"jJ")
            wait_for(lambda: "choose a delivery to focus" in terminal.text(), "TUI chooser")
            screen = terminal.text()
            require(self.first["pane_id"] in screen and self.latest["pane_id"] in screen,
                    "chooser omitted a saved destination")
            chooser = screen.rsplit("choose a delivery to focus", 1)[-1]
            require(chooser.index(self.latest["pane_id"]) < chooser.index(self.first["pane_id"]),
                    "chooser is not newest-first")
            (self.evidence / "tui-chooser.txt").write_text(screen)
            terminal.send(b"\x1b")
            wait_for(lambda: "choose a delivery to focus" not in terminal.text(), "Esc cancelling chooser")
            self.unchanged(before)
            terminal.send(b"J")
            wait_for(lambda: "choose a delivery to focus" in terminal.text(),
                     "chooser reopening after Esc cancelled it")
            terminal.send(b"j\r")
            wait_for(lambda: any(pane["pane_id"] == self.first["pane_id"] and pane.get("focused")
                                 for pane in self.panes()), "TUI historical selection")
            self.unchanged(before, allow_focus=True)
            if terminal.process.poll() is None:
                terminal.send(b"q")
            terminal.process.wait(timeout=5)
            require(terminal.process.returncode == 0, "TUI exited abnormally")
        finally:
            terminal.close()

    def restart(self):
        saved = self.history()
        self.stop_daemon("current")
        self.start_daemon("current", self.binary, self.environ)
        require(self.history() == saved, "history changed after daemon restart")
        require(json_data(self.rb("show"))["coordinator_handoffs"] == saved, "restart lost tree history")

    def protection(self):
        before = self.snapshot()
        for project in ["bad_slug", "acceptance-missing-project"]:
            result = self.rb("handoff", "r4", "--project", project)
            require(result.returncode not in [0, 124], f"project should fail promptly: {result}")
            require(self.history("r4") == [], "failed handoff appended history")
            self.unchanged(before)
        require(not (self.root / "projects/acceptance-missing-project").exists(), "unknown project was created")
        if self.first:
            result = self.rb("focus", "r4", "--handoff", self.first["id"])
            require(result.returncode not in [0, 124], "foreign-node handoff accepted")
            self.unchanged(before)

    def direct(self):
        before = self.panes()
        initial_inputs = self.events("input")
        json_data(self.rb("run", "r3", "--note", "ACCEPTANCE direct note"))
        wait_for(lambda: self.mark("r3") == "?", "direct completion at review")
        runs = json_data(self.rb("runs", "r3"))
        comments = json_data(self.rb("comments", "r3"))
        require(len(runs) == 1 and runs[0].get("ended_at") and runs[0].get("outcome") == "ok", repr(runs))
        require(any(record.get("body") == COMMENT for record in comments), repr(comments))
        require(SUMMARY in json.dumps(runs) + json.dumps(comments), "done summary missing")
        reports = wait_for(lambda: self.events("report") if len(self.events("report")) == 2 else None,
                           "two successful agent reports")
        require(all(record["code"] == 0 for record in reports), repr(reports))
        after = self.panes()
        added = [pane for pane in after if pane["pane_id"] not in {item["pane_id"] for item in before}]
        require(len(added) == 1 and added[0]["tab_id"] not in {item["tab_id"] for item in before},
                "direct dispatch should create one separate tab")
        require(len(self.events("input")) == len(initial_inputs) + 1, "direct dispatch resent coordinator input")
        require(self.mark("r3") == "?", "agent must not mark task finally done")
        return {"runs": runs, "comments": comments}

    def replace_agent(self):
        pane_id = self.latest["pane_id"]
        result = self.hc("pane", "send-keys", pane_id, "ctrl+c")
        require(result.returncode == 0, result.stderr)
        wait_for(lambda: any(record["pane"] == pane_id for record in self.events("exit")), "original agent exit")
        wait_for(lambda: not json_data(self.hc("pane", "get", pane_id))["result"]["pane"].get("agent"),
                 "pane returning to shell")
        result = self.hc("agent", "start", "acceptance-replacement", "--kind", "claude",
                         "--pane", pane_id, "--timeout", "6000")
        require(result.returncode == 0, result.stderr)
        def replacement_ready():
            pane = json_data(self.hc("pane", "get", pane_id))["result"]["pane"]
            identity = (pane.get("agent_session") or {}).get("value")
            return identity if identity and identity != self.latest["session_id"] else None
        identity = wait_for(replacement_ready, "actual replacement native identity")
        before = self.snapshot()
        result = self.rb("focus", "r1", "--handoff", self.latest["id"])
        require(result.returncode not in [0, 124], "replacement session accepted")
        require("session" in result.stderr.lower() or "identity" in result.stderr.lower(), result.stderr)
        self.unchanged(before)
        return {"original": self.latest["session_id"], "replacement": identity, "error": result.stderr}

    def legacy_identity(self):
        self.stop_daemon("current")
        database = self.root / "data/roadboard/roadboard.db"
        with sqlite3.connect(database) as connection:
            changed = connection.execute("UPDATE coordinator_handoffs SET session_id=NULL WHERE id=? AND node_id='r1'",
                                         (self.latest["id"],)).rowcount
            require(changed == 1, "legacy fixture did not affect exactly one isolated row")
        self.start_daemon("current", self.binary, self.environ)
        require(self.history()[0]["session_id"] is None, "legacy fixture not exposed through CLI")
        before = self.snapshot()
        result = self.rb("focus", "r1", "--handoff", self.latest["id"])
        require(result.returncode not in [0, 124], "unverifiable legacy session accepted")
        require("session" in result.stderr.lower() or "identity" in result.stderr.lower(), result.stderr)
        self.unchanged(before)
        return {"fixture": "stopped daemon, isolated SQLite session_id=NULL", "error": result.stderr}

    def gone_and_completed(self):
        saved = self.history()
        json_data(self.rb("set", "r1", "done"))
        require(self.mark("r1") == "x" and self.history() == saved, "completion removed history")
        before = self.snapshot()
        json_data(self.rb("focus", "r1", "--handoff", self.first["id"]))
        self.unchanged(before, allow_focus=True)
        json_data(self.hc("pane", "close", self.latest["pane_id"]))
        before = self.snapshot()
        result = self.rb("focus", "r1")
        require(result.returncode not in [0, 124], "gone latest coordinator should not fall back")
        self.unchanged(before)
        json_data(self.rb("focus", "r1", "--handoff", self.first["id"]))
        self.unchanged(before, allow_focus=True)

    def watcher(self):
        before_panes, before_inputs = self.panes(), self.events("input")
        with self.roadmap.open("a") as stream:
            stream.write("\n- [>] ACCEPTANCE watcher-only ready task\n  ^r5\n")
        wait_for(lambda: "ACCEPTANCE watcher-only" in self.rb("show").stdout, "file refresh")
        time.sleep(1)
        require([pane["pane_id"] for pane in self.panes()] == [pane["pane_id"] for pane in before_panes]
                and self.events("input") == before_inputs, "file watcher dispatched a task")

    def mixed_version(self):
        legacy = self.arguments.legacy_roadboard
        fixed_before = self.snapshot()
        fixed_tree = json_data(self.rb("show"))
        legacy_read = json_data(self.command(legacy, "show", environment=self.environ))
        self.save("legacy-read-fixed.json", {"fixed_cli": fixed_tree, "legacy_cli": legacy_read})
        require(legacy_read == fixed_tree, "legacy CLI cannot read the fixed daemon's tree")
        self.unchanged(fixed_before)
        environment = {**self.environ, "XDG_DATA_HOME": str(self.root / "legacy-data"),
                       "ROADBOARD_PATH": str(self.root / "legacy-vault/work/roadmap.md")}
        Path(environment["ROADBOARD_PATH"]).parent.mkdir(parents=True)
        Path(environment["ROADBOARD_PATH"]).write_text("# Legacy\n\n## Tasks\n- [ ] Legacy task\n  ^r1\n")
        self.start_daemon("legacy", legacy, environment)
        endpoint = self.root / "legacy-data/roadboard/roadboard.sock"
        proxy = RecordingProxy(self.root / "mixed.sock", endpoint)
        outcomes = []
        try:
            before = self.snapshot()
            initial_legacy_tree = json_data(self.command(legacy, "show", environment=environment))
            for arguments in [("handoff", "r1", "--project", PROJECT), ("handoffs", "r1"), ("focus", "r1")]:
                offset = len(proxy.requests)
                started = time.monotonic()
                response = self.command(self.binary, *arguments,
                    environment={**environment, "ROADBOARD_SOCKET": str(proxy.path)}, timeout=5)
                elapsed = time.monotonic() - started
                request_types = [request["type"] for request in proxy.requests[offset:]]
                outcomes.append({"command": arguments, "seconds": elapsed, "requests": request_types,
                                 "code": response.returncode, "error": response.stderr})
                self.save("mixed-version.json", {"legacy_sha256": sha256(legacy), "outcomes": outcomes,
                                                 "requests": proxy.requests, "proxy_errors": proxy.errors})
                require(response.returncode not in [0, 124] and elapsed < 5,
                        f"mixed-version request did not fail early: {outcomes[-1]}")
                message = response.stderr.lower()
                require("daemon" in message and ("restart" in message or
                        ("roadboard daemon stop" in message and "roadboard daemon kick" in message)),
                        f"missing actionable daemon restart error: {response.stderr}")
                require("hello" in request_types, "client skipped capability negotiation")
                require(not set(request_types) & {"handoff_to_coordinator", "list_coordinator_handoffs", "focus_coordinator"},
                        f"unsupported request was sent: {request_types}")
                self.unchanged(before)
            require(initial_legacy_tree == json_data(self.command(legacy, "show", environment=environment)),
                    "mixed-version clients mutated legacy state")
            require(self.daemons["legacy"][0].poll() is None, "mixed-version client stopped the legacy daemon")
            require(not proxy.errors, repr(proxy.errors))
        finally:
            proxy.close()
            self.stop_daemon("legacy")
        return {"legacy_cli_show_fixed_daemon": True, "coordinator_errors": outcomes}

    def run(self):
        self.prepare()
        self.start_runtime()
        cold = self.case(CASES[0], self.cold_handoff)
        repeated = self.case(CASES[1], self.repeat, cold)
        self.case(CASES[2], self.preview, cold)
        self.case(CASES[3], self.exact_focus, repeated)
        self.case(CASES[4], self.tui, repeated)
        self.case(CASES[5], self.restart, repeated)
        self.case(CASES[6], self.protection)
        self.case(CASES[7], self.direct)
        replaced = self.case(CASES[8], self.replace_agent, repeated)
        self.case(CASES[9], self.legacy_identity, replaced)
        self.case(CASES[10], self.gone_and_completed, repeated)
        self.case(CASES[11], self.watcher)
        self.case(CASES[12], self.mixed_version, bool(self.arguments.legacy_roadboard),
                  "optional --legacy-roadboard not supplied; mixed-version acceptance NOT run")

    def cleanup_step(self, name, operation):
        try:
            operation()
        except Exception as error:
            self.cleanup_errors.append({"step": name, "error": str(error)})

    def cleanup(self):
        for name in list(self.daemons):
            process, _, _ = self.daemons[name]
            self.cleanup_step(f"stop {name} daemon", lambda name=name: self.stop_daemon(name))
            def terminate_owned(process=process):
                if process.poll() is None:
                    process.terminate()
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait(timeout=5)
            self.cleanup_step(f"reap owned {name} process", terminate_owned)
        if self.project_created:
            def stop_ticker():
                require(self.hp("ticker", "stop", timeout=65).returncode == 0, "ticker stop failed")
                response = self.hp("ticker", "status")
                require(response.returncode == 0 and "not running" in response.stdout, response.stdout)
            self.cleanup_step("stop isolated projects ticker", stop_ticker)
        for name in reversed(self.started_sessions):
            def stop_session(name=name):
                records = self.sessions()
                record = next((record for record in records if record["name"] == name), None)
                if not record and name == self.session and self.nested_launched:
                    wait_for(lambda: any(item["name"] == name for item in self.sessions())
                             or (self.root / "nested-exit").exists(), "nested launch settling before cleanup", timeout=8)
                    record = next((item for item in self.sessions() if item["name"] == name), None)
                if record:
                    if record["running"]:
                        require(self.hc("session", "stop", name, "--json").returncode == 0,
                                f"stop failed for {name}")
                    wait_for(lambda: not any(record["name"] == name and record["running"]
                                             for record in self.sessions()), f"{name} stopped")
                    require(self.hc("session", "delete", name, "--json").returncode == 0,
                            f"delete failed for {name}")
                    require(not any(record["name"] == name for record in self.sessions()), f"{name} remains")
            self.cleanup_step(f"stop/delete {name}", stop_session)
            if name == self.session and self.outer:
                def close_outer():
                    existing = [pane for pane in self.panes(self.carrier) if pane["pane_id"] == self.outer]
                    if existing:
                        if self.nested_launched:
                            wait_for(lambda: (self.root / "nested-exit").exists(), "nested TUI returning to shell")
                        self.hc("pane", "process-info", "--pane", self.outer, session=self.carrier)
                        json_data(self.hc("pane", "close", self.outer, session=self.carrier))
                self.cleanup_step("close owned outer pane", close_outer)
        if self.carrier_terminal:
            self.cleanup_step("close carrier terminal", self.carrier_terminal.close)
        if self.environ:
            def verify_sessions():
                records = self.sessions()
                self.save("cleanup-sessions.json", records)
                require(not any(record["running"] or record["name"] in self.started_sessions for record in records),
                        "a sandbox session remains after cleanup")
            self.cleanup_step("verify all sandbox sessions stopped/deleted", verify_sessions)
        for source, destination in [(self.root / "agent-events", "agent-events"),
                                    (self.root / "projects", "projects"), (self.root / "vault", "vault"),
                                    (self.root / "c", "config")]:
            if source.exists():
                self.cleanup_step(f"preserve {destination}",
                    lambda source=source, destination=destination: shutil.copytree(source, self.evidence / destination,
                        ignore=lambda directory, names: [name for name in names
                            if name.endswith(".lock") or (Path(directory) / name).is_socket()]))
        if not self.cleanup_errors:
            self.cleanup_step("remove runtime directory", lambda: shutil.rmtree(self.root))
        self.save("cleanup.json", {"errors": self.cleanup_errors, "runtime_removed": not self.root.exists(),
                                   "root": str(self.root), "sessions": self.started_sessions})


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--roadboard", type=executable, required=True, help="patched binary; never builds or installs")
    parser.add_argument("--legacy-roadboard", type=executable,
                        help="optional immutable old binary, e.g. /var/tmp/rbhfix-20261121/legacy/roadboard")
    parser.add_argument("--herdr", type=executable, default=shutil.which("herdr") or "herdr")
    parser.add_argument("--projects", type=executable, default=os.environ.get("HERDR_PROJECTS_BIN")
                        or shutil.which("herdr-projects") or str(Path.home() / ".local/bin/herdr-projects"))
    parser.add_argument("--evidence-dir", type=lambda value: Path(value).expanduser().absolute(),
                        help="NEW directory for retained evidence; default /var/tmp/rbacc-evidence-*")
    parser.add_argument("--dry-run", action="store_true", help="validate arguments/list cases; no processes or files created")
    arguments = parser.parse_args()
    require(sys.version_info >= (3, 11), "Python 3.11+ required (standard library only)")
    require(not arguments.evidence_dir or not arguments.evidence_dir.exists(), "evidence directory must not exist")
    if arguments.dry_run:
        print(json.dumps({"mode": "dry-run", "roadboard": str(arguments.roadboard),
            "herdr": str(arguments.herdr), "projects": str(arguments.projects), "cases": CASES,
            "capability": CAPABILITY, "mixed_version": bool(arguments.legacy_roadboard),
            "safety": "isolated HOME/XDG/projects/data/roadmap; two unique named sessions; no default-session calls",
            "runtime_started": False}, indent=2))
        return 0
    harness = Acceptance(arguments)
    print(f"Evidence: {harness.evidence}\nDisposable runtime: {harness.root}", flush=True)
    def interrupted(signum, _frame):
        raise KeyboardInterrupt(f"signal {signum}")
    previous_handlers = {signum: signal.signal(signum, interrupted) for signum in [signal.SIGINT, signal.SIGTERM]}
    try:
        harness.run()
    except BaseException as error:
        harness.results.append({"name": "setup_or_interruption", "status": "FAIL", "error": str(error),
                                "traceback": traceback.format_exc()})
        harness.save("results.json", harness.results)
    finally:
        for signum in previous_handlers:
            signal.signal(signum, signal.SIG_IGN)
        try:
            harness.cleanup()
        finally:
            for signum, handler in previous_handlers.items():
                signal.signal(signum, handler)
    failed = [result["name"] for result in harness.results if result["status"] == "FAIL"]
    skipped = [result["name"] for result in harness.results if result["status"] == "SKIP"]
    try:
        final_hash = sha256(arguments.roadboard)
    except OSError:
        final_hash = None
    if harness.binary_hash and final_hash != harness.binary_hash:
        failed.append("binary_changed_during_acceptance_rerun_required")
    summary = {"passed": sum(result["status"] == "PASS" for result in harness.results),
               "failed": failed, "skipped": skipped, "cleanup_errors": harness.cleanup_errors,
               "evidence": str(harness.evidence), "runtime_removed": not harness.root.exists(),
               "binary_sha256_at_start": harness.binary_hash, "binary_sha256_at_end": final_hash}
    harness.save("summary.json", summary)
    print(json.dumps(summary, indent=2), flush=True)
    return int(bool(failed or harness.cleanup_errors))


if __name__ == "__main__":
    raise SystemExit(main())
