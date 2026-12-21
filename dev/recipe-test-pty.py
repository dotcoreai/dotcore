"""Run a recipe in a controlling terminal and answer only the expected prompts."""

import errno
import json
import os
import pty
import select
import signal
import sys
import time


def run(arguments, replies):
    pid, terminal = pty.fork()
    if pid == 0:
        os.execvp(arguments[0], arguments)

    output = bytearray()
    start = 0
    deadline = time.monotonic() + 300
    try:
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not select.select([terminal], [], [], remaining)[0]:
                raise TimeoutError(f"terminal command timed out; remaining prompts: {[prompt for prompt, _ in replies]}")
            try:
                chunk = os.read(terminal, 65536)
            except OSError as error:
                if error.errno != errno.EIO:
                    raise
                chunk = b""  # Linux reports a closed terminal as EIO.
            if not chunk:
                break
            output.extend(chunk)
            if replies:
                prompt, answer = replies[0]
                match = output.find(prompt.encode(), start)
                if match != -1:
                    start = match + len(prompt.encode())
                    os.write(terminal, answer.encode())
                    replies.pop(0)
    except BaseException:
        os.killpg(pid, signal.SIGKILL)
        raise
    finally:
        os.close(terminal)
        _, status = os.waitpid(pid, 0)
        sys.stdout.buffer.write(output)

    if replies:
        sys.exit(f"terminal closed before prompt: {replies[0][0]}")
    return os.waitstatus_to_exitcode(status)


if __name__ == "__main__":
    sys.exit(run(sys.argv[1:], json.load(sys.stdin)))
