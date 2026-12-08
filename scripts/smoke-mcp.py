#!/usr/bin/env python3
"""End-to-end checks for the MCP server, including what an agent must not be
able to do. Run from the repository root: python3 scripts/smoke-mcp.py"""
import json
import os
import subprocess
import sys

# Run against the suites' own Portal home (see scripts/test-home.sh).
if "PORTAL_HOME" not in os.environ:
    os.chdir(os.path.dirname(os.path.dirname(os.path.abspath(__file__))))
    os.execvp("sh", ["sh", "-c", '. scripts/test-home.sh && exec python3 "$0" "$@"', os.path.abspath(__file__)] + sys.argv[1:])

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
PORTAL = os.path.join(ROOT, "target/release/portal")
fails = 0


def check(name, ok, detail=""):
    global fails
    print(("ok   " if ok else "FAIL ") + name + ("" if ok else f": {detail}"))
    fails += 0 if ok else 1


class Mcp:
    def __init__(self, cwd):
        self.p = subprocess.Popen([PORTAL, "mcp"], cwd=cwd, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        self.n = 0

    def rpc(self, method, params=None):
        self.n += 1
        self.p.stdin.write(json.dumps({"jsonrpc": "2.0", "id": self.n, "method": method, "params": params or {}}) + "\n")
        self.p.stdin.flush()
        return json.loads(self.p.stdout.readline())

    def call(self, tool, **args):
        """Returns (ok, value): parsed JSON on success, the error text on failure."""
        result = self.rpc("tools/call", {"name": tool, "arguments": args})["result"]
        text = result["content"][0]["text"]
        return (False, text) if result["isError"] else (True, json.loads(text))


def cli(*args):
    return subprocess.run([PORTAL, *args], capture_output=True, text=True).stdout.strip()


mcp = Mcp(ROOT)
init = mcp.rpc("initialize", {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "smoke", "version": "0"}})
check("initialize", init["result"]["serverInfo"]["name"] == "portal", init)
tools = [t["name"] for t in mcp.rpc("tools/list")["result"]["tools"]]
check("tools are listed", {"sandbox_create", "sandbox_exec", "sandbox_fork", "sandbox_destroy"} <= set(tools), tools)

ok, made = mcp.call("sandbox_create", mounts=[{"host": "scripts", "guest": "/s", "ro": True}])
check("create with a relative mount inside the project", ok, made)
mine = made["id"] if ok else ""
ok, out = mcp.call("sandbox_exec", id=mine, command="cat; echo $X >&2; ls /s | grep -c smoke-mcp.py; exit 3", stdin="in", env={"X": "y"})
check("exec: stdin, env, stderr, exit code, mount", ok and out["exit_code"] == 3 and out["stdout"] == "in1\n" and out["stderr"] == "y\n", out)
ok, out = mcp.call("sandbox_exec", id=mine, command="echo x > /s/nope")
check("read-only mount rejects writes", ok and out["exit_code"] != 0, out)
ok, out = mcp.call("sandbox_write_file", id=mine, path="/data/deep/f.txt", content="héllo\n")
check("write_file", ok, out)
ok, out = mcp.call("sandbox_read_file", id=mine, path="/data/deep/f.txt")
check("read_file round trip", ok and out["content"] == "héllo\n", out)
ok, out = mcp.call("sandbox_exec", id=mine, command="sleep 30", timeout_ms=500)
check("exec timeout is an error", not ok and "timed out" in out, out)

# Mounts outside the server's folder.
for label, host in [("the home folder", os.path.expanduser("~")), ("a path that climbs out", "scripts/../.."), ("the root", "/")]:
    ok, out = mcp.call("sandbox_create", mounts=[{"host": host, "guest": "/h"}])
    check(f"mount of {label} is refused", not ok and "outside" in out, out)
ok, out = mcp.call("sandbox_create", raw_disk="/etc/hosts")
check("raw_disk is ignored for agents", ok, out)
extra = out["id"] if ok else ""

# A sandbox this server did not create must be invisible and untouchable.
foreign = cli("create")
check("a foreign sandbox exists", len(foreign) == 8, foreign)
for tool, args in [
    ("sandbox_exec", {"command": "true"}),
    ("sandbox_read_file", {"path": "/etc/passwd"}),
    ("sandbox_write_file", {"path": "/tmp/x", "content": "x"}),
    ("sandbox_fork", {}),
    ("sandbox_snapshot", {"name": "smoke-mcp-foreign"}),
    ("sandbox_destroy", {}),
]:
    ok, out = mcp.call(tool, id=foreign, **args)
    check(f"{tool} on a foreign sandbox is refused", not ok and "no such sandbox" in out, out)
ok, out = mcp.call("sandbox_snapshot", id=mine, name="docker")
check("a reserved image name is refused", not ok and "reserved" in out, out)
ok, out = mcp.call("sandbox_snapshot", id=mine, name="Docker")
check("a reserved name in another case is refused", not ok, out)
ok, listed = mcp.call("sandbox_list")
ids = [s["id"] for s in listed["sandboxes"]] if ok else []
check("list shows only this session's sandboxes", sorted(ids) == sorted([mine, extra]), listed)
check("the foreign sandbox is untouched", foreign in cli("ls"))

ok, out = mcp.call("sandbox_create", net="filtered", allow=["example.com"])
check("create with a filtered network", ok, out)
filtered = out["id"] if ok else ""
ok, out = mcp.call("sandbox_exec", id=filtered, command="wget -q -O - http://example.org/ 2>&1; ls /sys/class/net")
check("filtered sandbox refuses an unlisted host", ok and "403" in out["stdout"] and out["stdout"].strip().endswith("lo"), out)

for sid in [mine, extra, filtered]:
    ok, out = mcp.call("sandbox_destroy", id=sid)
    check(f"destroy own sandbox {sid}", ok, out)
ok, out = mcp.call("sandbox_exec", id=mine, command="true")
check("a destroyed sandbox is gone", not ok, out)
cli("destroy", foreign)

mcp.p.stdin.close()
print()
print("all passed" if fails == 0 else f"{fails} failed")
sys.exit(fails)
