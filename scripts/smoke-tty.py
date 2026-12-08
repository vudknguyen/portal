#!/usr/bin/env python3
"""Terminals and users through the real docker CLI: `docker run -it`,
`docker exec -it`, window sizes, Ctrl-C, `--user` and an image's USER.
Run from the repository root: python3 scripts/smoke-tty.py"""
import fcntl
import os
import pty
import select
import signal
import struct
import subprocess
import sys
import termios
import time

# Run against the suites' own Portal home (see scripts/test-home.sh).
if "PORTAL_HOME" not in os.environ:
    os.chdir(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    os.execvp("sh", ["sh", "-c", '. scripts/test-home.sh && exec python3 "$0" "$@"', os.path.abspath(__file__)] + sys.argv[1:])

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PORTAL = os.path.join(ROOT, "target/release/portal")
os.environ["DOCKER_HOST"] = "unix://" + os.path.join(os.environ["PORTAL_HOME"], "docker.sock")
fails = 0


def check(name, ok, detail=""):
    global fails
    print(("ok   " if ok else "FAIL ") + name + ("" if ok else f": {detail!r}"))
    fails += 0 if ok else 1


def docker(*args):
    done = subprocess.run(["docker", *args], capture_output=True, text=True)
    return done.returncode, done.stdout.strip(), done.stderr.strip()


def window(fd, pid, rows, cols):
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", rows, cols, 0, 0))
    os.kill(pid, signal.SIGWINCH)


def drive(argv, steps, rows=40, cols=132):
    """Run argv on a terminal. Each step waits for some text, then types."""
    pid, fd = pty.fork()
    if pid == 0:
        os.execvp(argv[0], argv)
    window(fd, pid, rows, cols)
    out = b""

    def read(until, limit):
        nonlocal out
        end = time.time() + limit
        while until not in out and time.time() < end:
            if select.select([fd], [], [], 0.2)[0]:
                try:
                    out += os.read(fd, 65536)
                except OSError:
                    break
        return until in out

    for wait, send in steps:
        if not read(wait.encode(), 30):
            out += f"\n[timed out waiting for {wait!r}]".encode()
            os.kill(pid, signal.SIGKILL)
            break
        if callable(send):
            send(fd, pid)
        else:
            os.write(fd, send.encode())
    read(b"\x00", 2)
    _, status = os.waitpid(pid, 0)
    return out.decode(errors="replace"), os.waitstatus_to_exitcode(status)


subprocess.run([PORTAL, "docker", "up"], capture_output=True)
docker("rm", "-f", "smoke-tty")

# Users.
code, out, _ = docker("run", "--rm", "--user", "nobody", "alpine", "sh", "-c", "id -u; id -g; echo $HOME")
check("--user by name", out.split() == ["65534", "65534", "/"], out)
code, out, _ = docker("run", "--rm", "--user", "1234:5678", "alpine", "id")
check("--user uid:gid", out == "uid=1234 gid=5678 groups=5678", out)
code, out, _ = docker("run", "--rm", "--user", "1234", "alpine", "sh", "-c", "touch /etc/x")
check("a plain user cannot write system files", code != 0, out)
code, out, err = docker("run", "--rm", "--user", "nosuch", "alpine", "id")
check("an unknown user is an error", code != 0 and "unable to find user" in err, err)
code, out, _ = docker("run", "--rm", "nginxinc/nginx-unprivileged:alpine", "id", "-un")
check("the image's USER applies", out == "nginx", out)

# Terminals.
code, out, _ = docker("run", "--rm", "alpine", "sh", "-c", "test -t 1 || echo pipe")
check("no terminal without -t", out == "pipe", out)
code, out, _ = docker("run", "--rm", "-t", "alpine", "sh", "-c", "tty; stty size")
check("-t gives a terminal", out.split() == ["/dev/pts/0", "24", "80"], out)

out, code = drive(["docker", "run", "--rm", "-it", "--name", "smoke-tty", "alpine", "sh"], [
    ("# ", 'stty size; echo fi""rst\n'),
    ("first\r\n", lambda fd, pid: (window(fd, pid, 50, 100), time.sleep(0.5), os.write(fd, b'stty size; echo sec""ond\n'))),
    ("second\r\n", "sleep 100\n"),
    ("sleep 100\r\n", lambda fd, pid: (time.sleep(0.5), os.write(fd, b"\x03"))),
    ("^C", 'echo int=$?; echo th""ird\n'),
    ("third\r\n", "exit 7\n"),
])
check("run -it: the shell sees the window size", "40 132\r\nfirst" in out, out)
check("run -it: a resize reaches the shell", "50 100\r\nsecond" in out, out)
check("run -it: Ctrl-C interrupts the command", "int=130" in out, out)
check("run -it: exit code", code == 7, code)

docker("rm", "-f", "smoke-tty")
docker("run", "-d", "--name", "smoke-tty", "--user", "nobody", "alpine", "sleep", "300")
code, out, _ = docker("exec", "smoke-tty", "id", "-un")
check("exec runs as the container's user", out == "nobody", out)
code, out, _ = docker("exec", "--user", "root", "smoke-tty", "id", "-un")
check("exec --user overrides it", out == "root", out)
out, code = drive(["docker", "exec", "-it", "smoke-tty", "sh"], [
    ("$ ", 'stty size; echo fi""rst\n'),
    ("first\r\n", "exit 3\n"),
])
check("exec -it: terminal and window size", "40 132\r\nfirst" in out, out)
check("exec -it: exit code", code == 3, code)
docker("rm", "-f", "smoke-tty")

print()
print("all passed" if fails == 0 else f"{fails} failed")
sys.exit(fails)
