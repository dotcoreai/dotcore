#!/usr/bin/env python3
"""Drives install.sh against fake tools in a pseudo-terminal, in a throwaway HOME.

Each case builds a clean environment and runs the real installer script, so what it
asserts is whether the script reaches its boundaries: the Docker preflight decision,
the Nix/profile install and the fresh join handoff. Nothing here changes the host.

A fake Unix socket, the real curl, an entirely clean PATH (no real docker, no real nix,
no development environment) and separate bundle directories stand in for the host's tools. The
fake bundle commands record their arguments, and the share file's content and mode, as markers.
"""

import http.server
import os
import pty
import re
import select
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time

REPO_ROOT = os.path.dirname(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
INSTALLER = os.path.join(REPO_ROOT, "installer", "install.sh")

# Bounded waits, never fixed sleeps: a case fails when its boundary does not appear.
READ_DELAY = 0.1

# Standard utilities the installer calls; the cases link them from the host into their PATH.
HOST_UTILITIES = [
    "basename", "cat", "cut", "dd", "dirname", "env", "head", "id", "ls", "mkdir", "mktemp", "od", "rm",
    "sed", "sleep", "stty", "tr", "wc",
]
PROMPT_TIMEOUT = 15
EXIT_TIMEOUT = 15
MARKER_TIMEOUT = 15

# A share string in the real format: the kind, then URL-safe base64.
SHARE = "dcshare1.eyJzaXRlIjoiZXhhbXBsZSJ9_Test-share"
NO_INSTALL_MARKERS = ["profile-add", "profile-upgrade", "profile-remove"]

# Shell functions the fake commands share: `hold` keeps a fake running for a signal case, bounded
# so a missed signal can't hang the run; `record_share_file` records the share file a fake got:
# its path, content and permissions.
FAKE_HELPERS = """
hold() {
  i=0
  while [ "$i" -lt 100 ]; do
    sleep 0.1
    i=$((i + 1))
  done
}

record_share_file() {
  printf '%s\\n' "$2" > "$DOTCORE_TEST_MARKERS/$1-share-path"
  cat "$2" > "$DOTCORE_TEST_MARKERS/$1-share-content"
  ls -ln "$2" | cut -c1-10 > "$DOTCORE_TEST_MARKERS/$1-share-mode"
}
"""

# The profile holds the bundle path in the `profile-bundle` marker; a case may start with one.
FAKE_NIX = "#!/bin/sh\n" + FAKE_HELPERS + """
case "$1" in
  profile)
    case "$2" in
      list)
        printf '{"elements":{}}\\n'
        ;;
      add | install)
        if [ "$3" = "--help" ]; then
          exit 0
        fi
        [ -z "${DOTCORE_JOIN_TOKEN:-}" ] || exit 1
        : > "$DOTCORE_TEST_MARKERS/profile-add"
        if [ "${DOTCORE_TEST_HOLD:-}" = install ]; then
          : > "$DOTCORE_TEST_MARKERS/install-held"
          hold
        fi
        printf '%s\\n' "$DOTCORE_TEST_BUNDLE" > "$DOTCORE_TEST_MARKERS/profile-bundle"
        ;;
      upgrade)
        : > "$DOTCORE_TEST_MARKERS/profile-upgrade"
        printf '%s\\n' "$DOTCORE_TEST_BUNDLE" > "$DOTCORE_TEST_MARKERS/profile-bundle"
        ;;
      remove)
        : > "$DOTCORE_TEST_MARKERS/profile-remove"
        rm -f "$DOTCORE_TEST_MARKERS/profile-bundle"
        ;;
    esac
    exit 0
    ;;
  flake)
    exit 0
    ;;
  eval)
    if [ "$2" = "--raw" ] && [ -f "$DOTCORE_TEST_MARKERS/profile-bundle" ]; then
      printf 'dotcore\\tfake\\t%s\\n' "$(cat "$DOTCORE_TEST_MARKERS/profile-bundle")"
    fi
    exit 0
    ;;
  --version)
    echo "1.0.0"
    exit 0
    ;;
esac
exit 0
"""

# A bundle's `dotc`: reports the site's folders and role, and records each `model` call with the
# share file it got. The add's exit code is settable per case.
FAKE_BUNDLE_DOT = "#!/bin/sh\n" + FAKE_HELPERS + """
case "$1" in
  --help)
    exit 0
    ;;
  --yaml)
    printf 'siteDir: %s\\ncacheDir: %s\\nrole: %s\\n' "$HOME/.local/state/dotcore/site" "$HOME/.cache/dotcore" "${DOTCORE_TEST_ROLE:-manager}"
    exit 0
    ;;
  node)
    if [ "$2" = "join" ]; then
      printf '%s\\n' "$*" > "$DOTCORE_TEST_MARKERS/join-args"
      printf '%s' "${DOTCORE_JOIN_TOKEN:-}" > "$DOTCORE_TEST_MARKERS/join-token"
      [ -t 0 ] && : > "$DOTCORE_TEST_MARKERS/join-on-terminal"
      : > "$DOTCORE_TEST_MARKERS/join-called"
      exit 0
    fi
    ;;
  model)
    printf '%s\\n' "$*" >> "$DOTCORE_TEST_MARKERS/dotc-calls"
    while [ $# -gt 0 ]; do
      if [ "$1" = --share-string-file ]; then
        record_share_file dotc "$2"
      fi
      shift
    done
    if [ "${DOTCORE_TEST_HOLD:-}" = add ]; then
      : > "$DOTCORE_TEST_MARKERS/add-held"
      hold
    fi
    exit "${DOTCORE_TEST_ADD_EXIT:-0}"
    ;;
esac
exit 0
"""


def fake_dotcore(name, takes_share):
    """A bundle's `dotcore` launcher, recording how it was started under the `name` markers.

    One that takes a share lists the option in its help; an older one has no help and exits 2.
    """
    # The installer's probe looks for this literal; the launcher's package tests
    # (nix/all-in-one/package.sh) assert that the real usage lists it.
    if takes_share:
        help_lines = 'echo "usage: dotcore [--site-dir <dir>] [--add-share-file <path>]"\n  exit 0'
    else:
        help_lines = 'echo "usage: dotcore [--site-dir <dir>]" >&2\n  exit 2'
    return "#!/bin/sh\n" + FAKE_HELPERS + f"""
if [ "$1" = --help ]; then
  {help_lines}
fi
printf '%s\\n' "$*" > "$DOTCORE_TEST_MARKERS/{name}-args"
if [ "$1" = --add-share-file ]; then
  record_share_file {name} "$2"
fi
exit 0
"""


class TestFailure(Exception):
    pass


def fake_uname(system, arch):
    return f"""#!/bin/sh
if [ "$1" = "-m" ]; then
  echo {arch}
else
  echo {system}
fi
"""


class Case:
    """A throwaway HOME with a curated PATH and the fake tools the installer calls."""

    def __init__(
        self,
        platform,
        socket_state,
        profile=None,
        new_takes_share=True,
        manager=False,
        process=False,
        management_host="127.0.0.1",
        env=None,
    ):
        """Builds the environment of one installer run.

        `platform` is "mac" or "linux"; `socket_state` is the Docker socket: absent, stopped or
        reachable. `profile` is the Dotcore already in the Nix profile: None, "capable" (takes a
        share) or "old". `new_takes_share` says whether the bundle an install adds takes a share.
        `manager` says whether a site manager answers at the management address, which names
        `management_host` and a free local port; `process` whether a `dotcore` process runs.
        `env` adds variables, such as the fakes' settings.
        """
        self.platform = platform
        self.tmp = tempfile.mkdtemp(prefix="installer-test-", dir="/tmp")
        self.bin = os.path.join(self.tmp, "bin")
        self.markers = os.path.join(self.tmp, "markers")
        self.bundle = os.path.join(self.tmp, "bundle")
        self.old_bundle = os.path.join(self.tmp, "old-bundle")
        self.runtime_dir = os.path.join(self.tmp, "run")
        self.temp_dir = os.path.join(self.tmp, "tmp")
        self.site_dir = os.path.join(self.tmp, ".local", "state", "dotcore", "site")
        self.socket_path = os.path.join(self.tmp, "docker.sock")
        self.server = None
        self.manager = None

        os.mkdir(self.bin)
        os.mkdir(self.markers)
        os.mkdir(self.runtime_dir, 0o700)
        os.mkdir(self.temp_dir)

        # The installer probes the socket with the same curl a real host would use.
        real_curl = shutil.which("curl")
        if not real_curl:
            raise TestFailure("no curl on PATH; the socket probe cannot be tested")
        os.symlink(real_curl, os.path.join(self.bin, "curl"))

        # The PATH holds only these links and fakes, so a Docker CLI on the host never leaks in.
        for tool in HOST_UTILITIES:
            real_tool = shutil.which(tool)
            if real_tool:
                os.symlink(real_tool, os.path.join(self.bin, tool))

        self._write_fake("nix", FAKE_NIX)
        self._write_fake("pgrep", "#!/bin/sh\nexit 0\n" if process else "#!/bin/sh\nexit 1\n")
        self._write_bundle(self.bundle, "dotcore", new_takes_share)
        if profile is not None:
            self._write_bundle(self.old_bundle, "old-dotcore", profile == "capable")
            with open(os.path.join(self.markers, "profile-bundle"), "w") as handle:
                handle.write(self.old_bundle + "\n")

        # The host may differ; Mac and Linux cases fake `uname` so both platforms run everywhere.
        system, arch = ("Linux", "x86_64") if platform == "linux" else ("Darwin", "arm64")
        self._write_fake("uname", fake_uname(system, arch))

        self._prepare_socket(socket_state)
        # Nothing listens on the port unless a manager answers, so no real local manager can.
        if manager:
            self.manager = FakeManager()
            self.management_port = self.manager.port
        else:
            self.management_port = free_port()
        self.env = {
            "HOME": self.tmp,
            "PATH": self.bin,
            "NO_COLOR": "1",
            "TERM": "dumb",
            "DOCKER_HOST": f"unix://{self.socket_path}",
            "XDG_RUNTIME_DIR": self.runtime_dir,
            "TMPDIR": self.temp_dir,
            "DOTCORE_TEST_MARKERS": self.markers,
            "DOTCORE_TEST_BUNDLE": self.bundle,
            "DOTCORE_MANAGEMENT_ADDR": f"{management_host}:{self.management_port}",
        }
        self.env.update(env or {})

    def _write_bundle(self, path, dotcore_name, takes_share):
        os.makedirs(os.path.join(path, "bin"))
        self._write_fake(os.path.join(path, "bin", "dotc"), FAKE_BUNDLE_DOT)
        self._write_fake(os.path.join(path, "bin", "dotcore"), fake_dotcore(dotcore_name, takes_share))

    def _write_fake(self, name, content):
        path = name if name.startswith("/") else os.path.join(self.bin, name)
        with open(path, "w") as handle:
            handle.write(content)
        os.chmod(path, 0o755)

    def _prepare_socket(self, socket_state):
        if socket_state == "reachable":
            self.server = ReachableSocketServer(self.socket_path)
            self.server.daemon = True
            self.server.start()
        elif socket_state == "stopped":
            # The file exists but nobody listens: the daemon is stopped.
            fd = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            fd.bind(self.socket_path)
            fd.close()
        # absent socket: nothing to prepare

    def cleanup(self):
        if self.server is not None:
            self.server.stop()
        if self.manager is not None:
            self.manager.stop()
        shutil.rmtree(self.tmp, ignore_errors=True)

    def marker(self, name):
        return os.path.exists(os.path.join(self.markers, name))

    def read_marker(self, name):
        with open(os.path.join(self.markers, name)) as handle:
            return handle.read()

    def share_files(self):
        """Every file left in the folders the installer may write the share file to."""
        return sorted(
            os.path.join(folder, name)
            for folder in (self.runtime_dir, self.temp_dir)
            for name in os.listdir(folder)
        )


class ReachableSocketServer(threading.Thread):
    """Answers the Docker ping API on a fake Unix socket, as a reachable daemon would."""

    def __init__(self, path):
        super().__init__()
        self.path = path
        self._stop = threading.Event()
        # Listening before the thread starts, so the installer's probe never runs before the socket
        # exists and mistakes a reachable daemon for an absent one.
        if os.path.exists(self.path):
            os.unlink(self.path)
        self._fd = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._fd.settimeout(0.2)
        self._fd.bind(self.path)
        self._fd.listen(2)

    def run(self):
        while not self._stop.is_set():
            try:
                conn, _ = self._fd.accept()
            except OSError:
                continue
            try:
                # A connection can arrive before curl writes its request.
                conn.settimeout(2)
                conn.recv(4096)
                conn.sendall(
                    b"HTTP/1.1 200 OK\r\n"
                    b"Content-Type: text/plain\r\n"
                    b"Content-Length: 2\r\n\r\nOK"
                )
            except OSError:
                pass
            finally:
                conn.close()

    def stop(self):
        self._stop.set()
        try:
            self._fd.close()
        except OSError:
            pass
        try:
            os.unlink(self.path)
        except OSError:
            pass


class FakeManager:
    """Answers HTTP on a free loopback port, as a running site manager's management API does."""

    class _Handler(http.server.BaseHTTPRequestHandler):
        def do_GET(self):
            self.send_response(400)
            self.end_headers()

        def log_message(self, *args):
            pass

    def __init__(self):
        self._server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), self._Handler)
        self.port = self._server.server_address[1]
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def stop(self):
        self._server.shutdown()
        self._server.server_close()


def free_port():
    """A loopback port nothing listens on: the system picks it, then it is released."""
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


# Makes the pseudo-terminal on stdout the controlling terminal of the new session, then runs the
# installer. The installer reads its prompts from /dev/tty; Linux attaches a controlling terminal
# to a new session only on request, macOS does it implicitly.
_LAUNCHER = """
import fcntl, os, sys, termios
fcntl.ioctl(1, termios.TIOCSCTTY, 0)
os.execv(sys.argv[1], sys.argv[1:])
"""


class Runner:
    """Runs install.sh in a pseudo-terminal and answers the prompts the cases expect.

    `piped` feeds the script on stdin, as `curl | sh` does, leaving the pseudo-terminal as the
    controlling terminal only.
    """

    def __init__(self, case, args, piped=False):
        self.case = case
        self.output = bytearray()
        self._master, slave = pty.openpty()
        self._tty_open = True
        script = open(INSTALLER, "rb") if piped else None
        command = ["/bin/sh", "-s", "--"] if piped else ["/bin/sh", INSTALLER]
        self._proc = subprocess.Popen(
            [sys.executable, "-c", _LAUNCHER] + command + args,
            stdin=script or slave,
            stdout=slave,
            stderr=slave,
            env=case.env,
            start_new_session=True,
        )
        if script:
            script.close()
        os.close(slave)

    @property
    def text(self):
        return self.output.decode("utf-8", "replace")

    def expect(self, pattern, description, timeout=PROMPT_TIMEOUT):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self._tty_open:
                readable, _, _ = select.select([self._master], [], [], READ_DELAY)
                if readable:
                    try:
                        chunk = os.read(self._master, 65536)
                    except OSError:
                        break
                    if not chunk:
                        break
                    self.output.extend(chunk)
            if re.search(pattern, self.text):
                return
            if self._proc.poll() is not None:
                raise TestFailure(
                    f"the installer stopped before reaching: {description}\n--- output ---\n{self.text}"
                )
        raise TestFailure(
            f"the installer never reached: {description}\n--- output ---\n{self.text}"
        )

    def write(self, data):
        os.write(self._master, data)

    def close_tty(self):
        self._tty_open = False
        os.close(self._master)

    def signal_group(self, signum):
        """Signals the installer and the commands it runs, as a terminal closing or `kill` would."""
        os.killpg(self._proc.pid, signum)

    def wait(self):
        """Wait for the installer to exit, draining its pseudo-terminal as it goes.

        The child blocks writing to the terminal while the harness does not read it, so
        this drains continuously until the child exits or a bounded deadline passes.
        """
        deadline = time.monotonic() + EXIT_TIMEOUT
        while time.monotonic() < deadline:
            if self._tty_open:
                readable, _, _ = select.select([self._master], [], [], READ_DELAY)
                if readable:
                    try:
                        chunk = os.read(self._master, 65536)
                    except OSError:
                        self._tty_open = False
                        continue
                    if not chunk:
                        self._tty_open = False
                        continue
                    self.output.extend(chunk)
            if self._proc.poll() is not None:
                return self._proc.poll()
        try:
            return self._proc.wait(timeout=1)
        except subprocess.TimeoutExpired:
            self._proc.kill()
            self._proc.wait()
            raise TestFailure(f"the installer did not exit\n--- output ---\n{self.text}")

    def wait_for_marker(self, name, timeout=MARKER_TIMEOUT):
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            if self.case.marker(name):
                return
            time.sleep(0.05)
            self._read_more()
        raise TestFailure(f"marker {name!r} never appeared\n--- output ---\n{self.text}")

    def _read_more(self):
        readable, _, _ = select.select([self._master], [], [], 0)
        if readable:
            try:
                chunk = os.read(self._master, 65536)
            except OSError:
                return
            if chunk:
                self.output.extend(chunk)

def check_output(runner, needles):
    for needle in needles:
        if needle not in runner.text:
            raise TestFailure(f"expected {needle!r} in output:\n--- output ---\n{runner.text}")


def check_absent(runner, needles):
    for needle in needles:
        if needle in runner.text:
            raise TestFailure(f"unexpected {needle!r} in output:\n--- output ---\n{runner.text}")


def check_exit(runner, code, expected):
    if code != expected:
        raise TestFailure(f"expected exit {expected}, got {code}\n--- output ---\n{runner.text}")


def check_equal(what, actual, expected):
    if actual != expected:
        raise TestFailure(f"{what}: expected {expected!r}, got {actual!r}")


def check_markers(case, present=(), absent=()):
    for name in present:
        if not case.marker(name):
            raise TestFailure(f"marker {name!r} is missing")
    for name in absent:
        if case.marker(name):
            raise TestFailure(f"marker {name!r} is present")


def check_share_handed(case, recorder):
    """Checks that `recorder` got a private share file holding the exact share string.

    Returns the file's path.
    """
    path = case.read_marker(f"{recorder}-share-path").strip()
    check_equal("share file folder", os.path.dirname(path), case.runtime_dir)
    check_equal("share file content", case.read_marker(f"{recorder}-share-content"), SHARE + "\n")
    check_equal("share file mode", case.read_marker(f"{recorder}-share-mode").strip(), "-rw-------")
    return path


def case_mac_decline():
    case = Case("mac", "absent")
    try:
        r = Runner(case, [])
        r.expect(r"Continue without Docker\?", "the macOS Docker warning prompt")
        r.write(b"n\n")
        code = r.wait()
        if code != 0:
            raise TestFailure(f"expected exit 0 after declining, got {code}\n{r.text}")
        check_output(r, ["Stopped"])
        if case.marker("profile-add"):
            raise TestFailure("the profile install ran after declining Docker")
    finally:
        case.cleanup()


def case_mac_tty_closed():
    case = Case("mac", "absent")
    try:
        r = Runner(case, [])
        r.expect(r"Continue without Docker\?", "the macOS Docker warning prompt")
        r.close_tty()
        code = r.wait()
        if code == 0:
            raise TestFailure("closing the terminal must stop the installer non-successfully")
        if case.marker("profile-add"):
            raise TestFailure("the profile install ran after the terminal closed")
    finally:
        case.cleanup()


def case_mac_accept_stopped():
    case = Case("mac", "stopped")
    try:
        r = Runner(case, [])
        r.expect(r"Continue without Docker\?", "the macOS Docker warning prompt")
        r.write(b"y\n")
        r.expect(r"Starting Dotcore", "the fresh-install countdown")
        r.write(b"\x1b")
        code = r.wait()
        if code != 0:
            raise TestFailure(f"expected exit 0 on accept, got {code}\n{r.text}")
        check_output(r, ["Continuing without Docker"])
        if not case.marker("profile-add"):
            raise TestFailure("the installer did not reach the nix profile install")
    finally:
        case.cleanup()


def case_mac_accept_absent():
    case = Case("mac", "absent")
    try:
        r = Runner(case, [])
        r.expect(r"Continue without Docker\?", "the macOS Docker warning prompt")
        r.write(b"y\n")
        r.expect(r"Starting Dotcore", "the fresh-install countdown")
        r.write(b"\x1b")
        code = r.wait()
        if code != 0:
            raise TestFailure(f"expected exit 0 on accept, got {code}\n{r.text}")
        check_output(
            r,
            [
                "Continuing without Docker",
                "Apps already set up on this Mac stay unavailable until Docker Desktop runs.",
            ],
        )
        if not case.marker("profile-add"):
            raise TestFailure("the installer did not reach the nix profile install")
    finally:
        case.cleanup()


def case_mac_reachable_no_cli(curl_config=None):
    case = Case("mac", "reachable")
    try:
        if curl_config:
            with open(os.path.join(case.tmp, ".curlrc"), "w") as handle:
                handle.write(curl_config)
        r = Runner(case, [])
        r.expect(r"Starting Dotcore", "the fresh-install countdown")
        r.write(b"\x1b")
        code = r.wait()
        if code != 0:
            raise TestFailure(f"expected exit 0 with reachable Docker, got {code}\n{r.text}")
        check_output(r, ["reachable"])
        if re.search(r"isn't reachable", r.text):
            raise TestFailure(f"the installer warned about Docker despite a reachable daemon\n{r.text}")
        if not case.marker("profile-add"):
            raise TestFailure("the installer did not reach the nix profile install")
    finally:
        case.cleanup()


def case_mac_join_handoff(piped):
    case = Case("mac", "absent")
    try:
        if piped:
            case.env["DOTCORE_JOIN_TOKEN"] = "dcjoin-test-token"
        r = Runner(case, ["--join"], piped=piped)
        r.expect(r"Continue without Docker\?", "the macOS Docker warning prompt")
        r.write(b"y\n")
        r.wait_for_marker("join-called")
        code = r.wait()
        if code != 0:
            raise TestFailure(f"expected exit 0 on the join handoff, got {code}\n{r.text}")
        check_markers(case, present=["profile-add", "join-on-terminal"])
        check_equal("join token", case.read_marker("join-token"), "dcjoin-test-token" if piped else "")
        if "dcjoin-test-token" in r.text:
            raise TestFailure("the installer printed the join token")
        check_equal("dotc arguments", case.read_marker("join-args"), "node join\n")
    finally:
        case.cleanup()


def case_join_without_terminal():
    case = Case("mac", "reachable")
    try:
        with open(INSTALLER, "rb") as script:
            result = subprocess.run(
                ["/bin/sh", "-s", "--", "--join"],
                stdin=script,
                capture_output=True,
                env=case.env,
                start_new_session=True,
                timeout=EXIT_TIMEOUT,
            )
        check_equal("exit code", result.returncode, 1)
        if b"needs a terminal" not in result.stderr:
            raise TestFailure(f"expected the terminal requirement, got {result.stderr!r}")
        check_markers(case, absent=NO_INSTALL_MARKERS + ["join-called"])
    finally:
        case.cleanup()


def case_join_refused():
    case = Case("mac", "reachable")
    try:
        token = "dcjoin-test-token"
        result = subprocess.run(
            ["/bin/sh", INSTALLER, "--join", token],
            capture_output=True,
            env=case.env,
            start_new_session=True,
            timeout=EXIT_TIMEOUT,
        )
        check_equal("exit code", result.returncode, 1)
        if token.encode() in result.stdout or token.encode() in result.stderr:
            raise TestFailure("the installer printed the rejected join token")
        if b"Unknown option" not in result.stderr:
            raise TestFailure("expected the refusal of a token on the command line")
        check_markers(case, absent=NO_INSTALL_MARKERS + ["join-called"])
    finally:
        case.cleanup()


def case_linux_unchanged():
    case = Case("linux", "absent")
    try:
        r = Runner(case, [])
        r.expect(r"Docker isn't installed", "the Linux Docker prerequisite failure")
        code = r.wait()
        if code != 1:
            raise TestFailure(f"expected exit 1 on the Linux failure, got {code}\n{r.text}")
        if case.marker("profile-add"):
            raise TestFailure("the Linux failure must stop before the nix profile install")
    finally:
        case.cleanup()


def case_share_new_machine():
    case = Case("mac", "reachable")
    try:
        r = Runner(case, ["--add-share", SHARE])
        r.expect(r"Starting Dotcore and adding the model in", "the share countdown")
        r.write(b"\r")
        check_exit(r, r.wait(), 0)
        path = check_share_handed(case, "dotcore")
        check_equal("dotcore arguments", case.read_marker("dotcore-args"), f"--add-share-file {path}\n")
        # The launcher takes the file over, so it stays for it.
        check_equal("files left", case.share_files(), [path])
        check_markers(case, present=["profile-add"], absent=["dotc-calls"])
        check_absent(r, [SHARE])
    finally:
        case.cleanup()


def case_share_capable_running(add_exit, management_host="127.0.0.1"):
    case = Case(
        "linux",
        "absent",
        profile="capable",
        manager=True,
        management_host=management_host,
        env={"DOTCORE_TEST_ADD_EXIT": str(add_exit)},
    )
    try:
        r = Runner(case, [f"--add-share={SHARE}"])
        check_exit(r, r.wait(), add_exit)
        path = check_share_handed(case, "dotc")
        check_equal(
            "dotc calls",
            case.read_marker("dotc-calls"),
            f"model share add --share-string-file {path} --manager 127.0.0.1:{case.management_port} --timeout 2m\n",
        )
        check_equal("files left", case.share_files(), [])
        check_markers(case, absent=NO_INSTALL_MARKERS + ["dotcore-args", "old-dotcore-args"])
        # dotc reports the outcome; the installer adds no line of its own after the step.
        check_equal("output after the add step", r.text.split("Adding the shared model")[1].strip(), "")
        # Linux with no Docker would fail its check: the share path skips it.
        check_absent(r, [SHARE, "Checking Docker", "Docker isn't installed"])
    finally:
        case.cleanup()


def case_share_capable_stopped(process=False):
    case = Case("linux", "absent", profile="capable", process=process)
    try:
        r = Runner(case, ["--add-share", SHARE])
        r.expect(r"Starting Dotcore and adding the model in", "the share countdown")
        r.write(b"\r")
        check_exit(r, r.wait(), 0)
        path = check_share_handed(case, "old-dotcore")
        check_equal("dotcore arguments", case.read_marker("old-dotcore-args"), f"--add-share-file {path}\n")
        check_equal("files left", case.share_files(), [path])
        check_markers(case, absent=NO_INSTALL_MARKERS + ["dotc-calls", "dotcore-args"])
        check_absent(r, [SHARE, "Checking Docker"])
    finally:
        case.cleanup()


def case_share_old_install():
    case = Case("mac", "reachable", profile="old")
    try:
        r = Runner(case, ["--add-share", SHARE])
        r.expect(r"Dotcore is already here", "the existing-install prompt")
        r.write(b"\n")
        r.expect(r"Starting Dotcore and adding the model in", "the share countdown")
        r.write(b"\r")
        check_exit(r, r.wait(), 0)
        path = check_share_handed(case, "dotcore")
        check_equal("dotcore arguments", case.read_marker("dotcore-args"), f"--add-share-file {path}\n")
        check_markers(case, present=["profile-add"], absent=["old-dotcore-args", "dotc-calls"])
        check_absent(r, [SHARE])
    finally:
        case.cleanup()


def case_share_installed_while_running(profile, needles):
    case = Case("mac", "reachable", profile=profile, manager=True)
    try:
        r = Runner(case, ["--add-share", SHARE])
        if profile is not None:
            r.expect(r"Dotcore is already here", "the existing-install prompt")
            r.write(b"\n")
        check_exit(r, r.wait(), 1)
        check_output(r, needles + ["run the same installer command again"])
        check_equal("files left", case.share_files(), [])
        check_markers(case, present=["profile-add"], absent=["dotc-calls", "dotcore-args", "old-dotcore-args"])
        check_absent(r, [SHARE, str(case.management_port)])

        if profile == "old":
            # The installed client rejects the old manager until it restarts.
            for status in (1, 0):
                case.env["DOTCORE_TEST_ADD_EXIT"] = str(status)
                retry = Runner(case, ["--add-share", SHARE])
                check_exit(retry, retry.wait(), status)
                check_absent(retry, [SHARE, "Checking Docker", "Installing Dotcore"])
                check_equal("files left", case.share_files(), [])
            check_equal("retry calls", len(case.read_marker("dotc-calls").splitlines()), 2)
    finally:
        case.cleanup()


def case_share_still_lacking():
    case = Case("mac", "reachable", profile="old", new_takes_share=False)
    try:
        r = Runner(case, ["--add-share", SHARE])
        r.expect(r"Dotcore is already here", "the existing-install prompt")
        r.write(b"\n")
        r.expect(r"Starting Dotcore in", "the plain start countdown")
        r.write(b"\r")
        check_exit(r, r.wait(), 0)
        check_equal("dotcore arguments", case.read_marker("dotcore-args"), "\n")
        check_output(r, ["can't add a shared model", "Models > Catalog, then Add from a friend"])
        check_equal("files left", case.share_files(), [])
        check_markers(case, present=["profile-add"], absent=["dotc-calls", "dotcore-share-path"])
        check_absent(r, [SHARE])
    finally:
        case.cleanup()


def case_share_joined_node():
    case = Case("linux", "absent", profile="capable", env={"DOTCORE_TEST_ROLE": "joined-node"})
    try:
        os.makedirs(case.site_dir)
        r = Runner(case, ["--add-share", SHARE])
        check_exit(r, r.wait(), 1)
        check_output(r, ["This machine is a node of another site", "that site's console"])
        check_equal("files left", case.share_files(), [])
        check_markers(case, absent=NO_INSTALL_MARKERS + ["dotc-calls", "old-dotcore-args"])
        check_absent(r, [SHARE, "Checking Docker"])
    finally:
        case.cleanup()


def case_share_refused(args, message):
    case = Case("linux", "absent", profile="capable")
    try:
        r = Runner(case, args)
        check_exit(r, r.wait(), 1)
        check_output(r, [message])
        check_markers(case, absent=NO_INSTALL_MARKERS + ["dotc-calls", "old-dotcore-args", "join-called"])
        check_equal("files left", case.share_files(), [])
        # A wrong value is still never printed back.
        check_absent(r, [SHARE, "notashare"])
    finally:
        case.cleanup()


def case_share_cancelled(profile, needles, unexpected):
    case = Case("mac", "reachable", profile=profile)
    try:
        r = Runner(case, ["--add-share", SHARE])
        r.expect(r"Starting Dotcore and adding the model in", "the share countdown")
        r.write(b"\x1b")
        check_exit(r, r.wait(), 0)
        check_output(r, ["Not started. Run the same installer command again"] + needles)
        check_equal("files left", case.share_files(), [])
        check_markers(case, absent=["old-dotcore-args", "dotcore-args", "dotc-calls"])
        check_absent(r, [SHARE] + unexpected)
    finally:
        case.cleanup()


def case_share_interrupted_install():
    case = Case("mac", "reachable", env={"DOTCORE_TEST_HOLD": "install"})
    try:
        r = Runner(case, ["--add-share", SHARE])
        r.wait_for_marker("install-held")
        r.write(b"\x03")
        check_exit(r, r.wait(), 130)
        check_equal("files left", case.share_files(), [])
        check_markers(case, absent=["profile-bundle", "dotcore-args", "dotc-calls"])
        check_absent(r, [SHARE])
    finally:
        case.cleanup()


def case_share_terminated_add():
    case = Case("linux", "absent", profile="capable", manager=True, env={"DOTCORE_TEST_HOLD": "add"})
    try:
        r = Runner(case, ["--add-share", SHARE])
        r.wait_for_marker("add-held")
        path = check_share_handed(case, "dotc")
        check_equal("files during the add", case.share_files(), [path])
        r.signal_group(signal.SIGTERM)
        check_exit(r, r.wait(), 143)
        check_equal("files left", case.share_files(), [])
        check_absent(r, [SHARE])
    finally:
        case.cleanup()


def main():
    cases = [
        ("macOS: decline without Docker stops before the profile install", case_mac_decline),
        ("macOS: closing the terminal stops before the profile install", case_mac_tty_closed),
        ("macOS: a stopped socket accepts with no Docker CLI and installs", case_mac_accept_stopped),
        ("macOS: an absent socket accepts and installs with no Docker CLI", case_mac_accept_absent),
        ("macOS: a reachable socket installs without a warning", case_mac_reachable_no_cli),
        (
            "macOS: a user curl config can't make a reachable socket look unreachable",
            lambda: case_mac_reachable_no_cli('output = "/nonexistent-dir/ping"\n'),
        ),
        ("macOS: a fresh join handoff runs without Docker", lambda: case_mac_join_handoff(False)),
        ("Join: a piped run passes the token only to dotc", lambda: case_mac_join_handoff(True)),
        ("Join: a piped run without a terminal fails before any change", case_join_without_terminal),
        ("Join: a token after --join is refused without echoing it", case_join_refused),
        ("Linux: the Docker prerequisite fails unchanged with no CLI", case_linux_unchanged),
        ("Share: a new machine installs, then hands a private share file to dotcore", case_share_new_machine),
        (
            "Share: a site manager that answers gets the add with no install or Docker check",
            lambda: case_share_capable_running(0),
        ),
        (
            "Share: a wildcard management address is dialed on loopback",
            lambda: case_share_capable_running(0, management_host="0.0.0.0"),
        ),
        ("Share: an add not ready in time ends with dotc's exit code", lambda: case_share_capable_running(124)),
        ("Share: no manager answering the add ends with dotc's exit code", lambda: case_share_capable_running(69)),
        ("Share: a failed add ends with dotc's exit code", lambda: case_share_capable_running(1)),
        ("Share: a stopped Dotcore that takes shares starts with it, no install", case_share_capable_stopped),
        (
            "Share: another site's dotcore process doesn't count as this site running",
            lambda: case_share_capable_stopped(process=True),
        ),
        ("Share: an old install updates, then hands the share over", case_share_old_install),
        (
            "Share: an old install updated while running asks for a restart and fails",
            lambda: case_share_installed_while_running(
                "old", ["Dotcore is running and keeps its old version until you restart it"]
            ),
        ),
        (
            "Share: a fresh install while another Dotcore answers says so and fails",
            lambda: case_share_installed_while_running(
                None, ["Dotcore is installed, but another Dotcore already answers at its management address"]
            ),
        ),
        ("Share: an update still without the option starts plainly with the console hint", case_share_still_lacking),
        ("Share: a joined node refuses before any change", case_share_joined_node),
        (
            "Share: --join with --add-share is refused",
            lambda: case_share_refused(["--join", "--add-share", SHARE], "don't go together"),
        ),
        (
            "Share: a value that isn't a share string is refused",
            lambda: case_share_refused(["--add-share", "notashare"], "The --add-share value isn't a share string."),
        ),
        (
            "Share: uninstall with --add-share is refused",
            lambda: case_share_refused(["uninstall", "--add-share", SHARE], "doesn't go with uninstall"),
        ),
        (
            "Share: a cancelled countdown with nothing installed leaves no share file",
            lambda: case_share_cancelled("capable", [], ["Next steps"]),
        ),
        (
            "Share: a cancelled countdown after a fresh install shows the next steps",
            lambda: case_share_cancelled(None, ["Next steps", "To start this machine as the manager of a new site"], []),
        ),
        ("Share: an interrupt during the install leaves no share file", case_share_interrupted_install),
        ("Share: a TERM during the add deletes the share file", case_share_terminated_add),
    ]

    failed = 0
    for name, fn in cases:
        print(f"- {name}", flush=True)
        try:
            fn()
            print("  ok", flush=True)
        except TestFailure as error:
            failed += 1
            print(f"  FAILED: {error}", flush=True)
        except Exception as error:  # a harness error is still a failure
            failed += 1
            print(f"  HARNESS ERROR: {error}", flush=True)

    if failed:
        print(f"\n{failed} of {len(cases)} installer cases failed")
        sys.exit(1)
    print(f"\nAll {len(cases)} installer cases passed")


if __name__ == "__main__":
    main()
