#!/usr/bin/env python3
"""Benchmarks of what Docker clients wait for, against one build or two.

  scripts/bench-docker.py                          this build
  scripts/bench-docker.py --against BUILD          two builds, in alternation
  scripts/bench-docker.py --check bench/docker.json    fail on what got slower
  scripts/bench-docker.py --list                   the scenarios

  --portal BUILD   what to measure; default target/release/portal
  --against BUILD  the "before" to compare it with
  --only WORD      scenarios whose name has WORD (may be repeated)
  --rounds N       samples of each step per pass (default 10)
  --passes N       times to go through it all, per build (default 2)
  --idle           also CPU and memory with four idle containers (90 s a pass)
  --raw            also every sample, in order, for looking into a slow one
  --save FILE      keep the medians, for --check on this same Mac
  --check FILE     compare with kept medians; exit 1 if any is 25% (and 3 ms) worse

A BUILD is a portal binary, or BINARY,IMAGES with the folder of guest images
(minimal/ and kernel-alpine/, each a kernel and an initramfs) to run it with;
without one, the images of the home are used as they are. To keep a build for
later: copy target/release/portal, and those two image folders.

It runs in the smoke suites' home (~/.portal-test, or $PORTAL_TEST_HOME),
whose daemon it restarts; ~/.portal is left alone. Two builds alternate pass
by pass, so that whatever else this Mac is doing hits both alike. A new
scenario is a function with @scenario that calls `timed` around each step.
"""
import argparse, atexit, http.client, json, os, re, shutil, signal, socket, subprocess, sys, tempfile, time
import statistics as st

here = os.path.dirname(os.path.abspath(__file__))
IMAGE = "busybox:1.37"
SCENARIOS = {}
results = {}
home = os.environ.get("PORTAL_TEST_HOME") or os.path.expanduser("~/.portal-test")
env = {**os.environ, "PORTAL_HOME": home, "DOCKER_CONFIG": f"{home}/docker-config", "PORTAL_POOL": "0"}
for name in ("DOCKER_HOST", "DOCKER_CONTEXT", "PORTAL_DHCP"):
    env.pop(name, None)
cli_env = {**env, "DOCKER_HOST": f"unix://{home}/docker.sock"}
portal = None


def scenario(f):
    SCENARIOS[f.__name__.replace("_", "-")] = f
    return f


# ---- Talking to Portal

class Conn(http.client.HTTPConnection):
    def __init__(self):
        super().__init__("portal")

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.connect(f"{home}/docker.sock")


def api(method, path, body=None, check=True):
    c = Conn()
    data = json.dumps(body) if body is not None else None
    c.request(method, "/v1.47" + path, data, {"Content-Type": "application/json"} if data else {})
    r = c.getresponse()
    raw = r.read()
    c.close()
    if check and r.status not in (200, 201, 204):
        raise RuntimeError(f"{method} {path}: {r.status} {raw[:300]!r}")
    return raw


def record(name, value):
    results.setdefault(name, []).append(value)


def timed(name, f):
    t = time.perf_counter()
    out = f()
    record(name, (time.perf_counter() - t) * 1000)
    return out


def create(cmd, host=None, **more):
    body = {"Image": IMAGE, "Cmd": cmd, "HostConfig": host or {}, "Labels": {"bench": "1"}, **more}
    return json.loads(api("POST", "/containers/create", body))["Id"]


def start(cid):
    api("POST", f"/containers/{cid}/start")


def remove(cid):
    api("DELETE", f"/containers/{cid}?force=1")


def run(*argv, **kw):
    return subprocess.run(argv, env=cli_env, capture_output=True, text=True, **kw)


# ---- Scenarios

@scenario
def boot(rounds):
    """A bare VM, booted from nothing, without and with a network."""
    for net in ("none", "nat"):
        for _ in range(rounds):
            out = subprocess.run([portal, "create", "--net", net], env={**env, "PORTAL_VERBOSE": "1"},
                                 capture_output=True, text=True, check=True)
            took = re.search(r"^create: ([\d.]+) ms", out.stdout + out.stderr, re.M)
            record(f"VM boot, network {net}", float(took[1]))
            subprocess.run([portal, "rm", out.stdout.split()[0]], env=env, capture_output=True, check=True)


@scenario
def container(rounds):
    """The life of a short container, step by step."""
    for _ in range(rounds):
        t = time.perf_counter()
        cid = timed("container create", lambda: create(["true"]))
        timed("container start", lambda: start(cid))
        timed("container exit and wait", lambda: api("POST", f"/containers/{cid}/wait"))
        timed("container remove", lambda: remove(cid))
        record("container, all steps", (time.perf_counter() - t) * 1000)


@scenario
def docker_run(rounds):
    """`docker run --rm`, as typed: the CLI's own time included."""
    for _ in range(rounds):
        timed("docker run --rm", lambda: run("docker", "run", "--rm", IMAGE, "true", check=True))


@scenario
def network(rounds):
    """Until a new container has had an answer from the Mac. Being started
    is no use if the first packets are then lost."""
    # The Mac refuses the connection, which is an answer too; nc says so.
    ask = "g=$(ip route | awk '/default/{print $3}'); nc -w 5 $g 9 2>&1 </dev/null; echo done"
    for _ in range(rounds):
        out = timed("run + first answer from the network",
                    lambda: run("docker", "run", "--rm", IMAGE, "sh", "-c", ask, check=True)).stdout
        if "done" not in out:
            raise RuntimeError(f"network scenario: {out!r}")


@scenario
def port(rounds):
    """From start until a published port answers."""
    serve = "echo hi > /tmp/index.html; exec httpd -f -p 80 -h /tmp"
    for _ in range(rounds):
        cid = create(["sh", "-c", serve], {"PortBindings": {"80/tcp": [{"HostPort": ""}]}})

        def answers():
            start(cid)
            ports = json.loads(api("GET", f"/containers/{cid}/json"))["NetworkSettings"]["Ports"]
            number = int(ports["80/tcp"][0]["HostPort"])
            for _ in range(2000):
                try:
                    c = http.client.HTTPConnection("127.0.0.1", number, timeout=5)
                    c.request("GET", "/index.html")
                    if c.getresponse().read() == b"hi\n":
                        return
                except (OSError, http.client.HTTPException):
                    time.sleep(0.002)
            raise RuntimeError("the published port never answered")

        timed("start until a published port answers", answers)
        remove(cid)


@scenario
def volume(rounds):
    """A container that writes to a named volume, and its end."""
    api("POST", "/volumes/create", {"Name": "portal-bench"})
    try:
        for _ in range(rounds):
            timed("run with a volume", lambda: run(
                "docker", "run", "--rm", "-v", "portal-bench:/v", IMAGE, "sh", "-c", "echo x > /v/x", check=True))
    finally:
        api("DELETE", "/volumes/portal-bench", check=False)


@scenario
def compose(rounds):
    """A Compose stack of three services: up, then down."""
    service = f"image: {IMAGE}, command: sleep 100000, init: true"
    with tempfile.TemporaryDirectory() as work:
        with open(f"{work}/compose.yaml", "w") as f:
            f.write("services:\n" + "".join(f"  s{n}: {{ {service} }}\n" for n in range(3)))
        compose = ("docker", "compose", "-p", "portal-bench", "-f", f"{work}/compose.yaml")
        try:
            for _ in range(max(3, rounds // 3)):
                timed("compose up, 3 services", lambda: run(*compose, "up", "-d", check=True))
                timed("compose down, 3 services", lambda: run(*compose, "down", "-t", "0", check=True))
        finally:
            run(*compose, "down", "-t", "0", "-v")


@scenario
def requests(rounds):
    """Calls the app and the CLI make all the time, with containers up."""
    ids = [create(["sleep", "100000"]) for _ in range(4)]
    for cid in ids:
        start(cid)

    def execute():
        body = {"Cmd": ["true"], "AttachStdout": True}
        e = json.loads(api("POST", f"/containers/{ids[0]}/exec", body))["Id"]
        api("POST", f"/exec/{e}/start", {"Detach": False, "Tty": False})

    for _ in range(rounds):
        timed("exec", execute)
        timed("list containers", lambda: api("GET", "/containers/json?all=1"))
        timed("inspect", lambda: api("GET", f"/containers/{ids[0]}/json"))
        timed("list images", lambda: api("GET", "/images/json"))
    if opts.idle:
        idle()
    for cid in ids:
        timed("remove a running container", lambda: remove(cid))


def idle():
    pid = daemon_pids()[0]
    time.sleep(60)  # past the engine VM's own idle shutdown
    runners = [int(l.split()[0]) for l in ps("pid=,ppid=") if l.split()[1] == str(pid)]
    # macOS runs each VM in a process of its own; those of others (Colima,
    # the usual Portal) were there before this pass.
    vms = vm_pids() - foreign_vms
    if len(vms) != len(runners):
        print(f"note: {len(vms)} new VM processes for {len(runners)} containers; the idle figures may be off")
    cpu = lambda: sum(cpu_seconds(p) for p in [pid, *runners, *vms])
    before, t = cpu(), time.time()
    time.sleep(30)
    record("idle: CPU, % of one core", (cpu() - before) * 100 / (time.time() - t))
    record("idle: daemon memory, MB", footprint(pid))
    for r in runners:
        record("idle: runner memory, MB each", footprint(r))
    for vm in vms:
        record("idle: VM memory, MB each", footprint(vm))


# ---- Processes, builds, results

def ps(columns):
    return subprocess.run(["ps", "-axo", columns], capture_output=True, text=True).stdout.splitlines()


def vm_pids():
    return {int(l.split()[0]) for l in ps("pid=,comm=") if l.endswith("com.apple.Virtualization.VirtualMachine")}


def daemon_pids():
    return [int(l.split()[0]) for l in ps("pid=,command=") if l.rstrip().endswith(f"portal daemon home={home}")]


def cpu_seconds(pid):
    total = 0.0
    for part in subprocess.run(["ps", "-o", "time=", "-p", str(pid)], capture_output=True, text=True).stdout.split(":"):
        total = total * 60 + float(part.strip() or 0)
    return total


def footprint(pid):
    """Physical footprint in MB, as Activity Monitor shows it."""
    out = subprocess.run(["footprint", "-p", str(pid)], capture_output=True, text=True).stdout
    m = re.search(r"phys_footprint: ([\d.]+) (KB|MB|GB)", out)
    return float(m[1]) * {"KB": 1 / 1024, "MB": 1, "GB": 1024}[m[2]] if m else 0.0


def down():
    for command in (["docker", "down"], ["shutdown"]):
        subprocess.run([portal, *command], env=env, capture_output=True)
    for _ in range(300):
        if not daemon_pids():
            return
        time.sleep(0.05)
    sys.exit("the test home's daemon did not stop")


def cleanup():
    for c in json.loads(api("GET", "/containers/json?all=1&filters=%7B%22label%22:%5B%22bench%22%5D%7D")):
        api("DELETE", f"/containers/{c['Id']}?force=1", check=False)


KEPT = [f"{image}/{file}" for image in ("minimal", "kernel-alpine") for file in ("kernel", "initramfs")]


def install(images):
    for file in KEPT:
        # Cloned next to its place, then moved: never a half-written kernel.
        shutil.copyfile(f"{images}/{file}", f"{home}/images/{file}.bench")
        os.replace(f"{home}/images/{file}.bench", f"{home}/images/{file}")


def one_pass(build, into):
    """Every chosen scenario once, on one build; samples go to `into`."""
    global portal, results, foreign_vms
    portal, _, images = build.partition(",")
    portal, results = os.path.abspath(portal), into
    down()
    foreign_vms = vm_pids()
    if images:
        install(images)
    timed("daemon start", lambda: subprocess.run([portal, "docker", "up"], env=env, capture_output=True, check=True))
    try:
        timed("engine VM boot, first image list", lambda: api("GET", "/images/json"))
        try:
            api("GET", f"/images/{IMAGE}/json")
        except RuntimeError:  # not here yet
            api("POST", "/images/create?fromImage=" + IMAGE.replace(":", "&tag="))
        cleanup()
        warm = create(["true"])  # makes the image's root disk, once
        start(warm)
        api("POST", f"/containers/{warm}/wait")
        remove(warm)
        for name, f in SCENARIOS.items():
            if not opts.only or any(word in name for word in opts.only):
                f(opts.rounds)
    finally:
        cleanup()
        down()


def p95(values):
    return sorted(values)[min(len(values) - 1, int(len(values) * 0.95))]


def table(old, new):
    """Medians, and the slow tail (p95) of each build: a change that helps
    the median by losing a packet now and then shows only there."""
    row = "{:40} {:>9} {:>9} {:>8} {:>12} {:>9} {:>4}"
    print(row.format("ms, unless it says otherwise", "before", "now", "change", "p95 before", "p95 now", "n"))
    for name, values in new.items():
        now, was = st.median(values), old.get(name)
        before, tail = (st.median(was), f"{p95(was):.1f}") if isinstance(was, list) else (was, "")
        change = f"{(now / before - 1) * 100:+.0f}%" if before else ""
        print(row.format(name, f"{before:.1f}" if before is not None else "", f"{now:.1f}", change, tail,
                         f"{p95(values):.1f}", len(values)))


parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
parser.add_argument("--portal", default=f"{here}/../target/release/portal")
parser.add_argument("--against")
parser.add_argument("--only", action="append")
parser.add_argument("--rounds", type=int, default=10)
parser.add_argument("--passes", type=int, default=2)
parser.add_argument("--idle", action="store_true")
parser.add_argument("--save")
parser.add_argument("--raw", action="store_true")
parser.add_argument("--check")
parser.add_argument("--list", action="store_true")
opts = parser.parse_args()
if opts.list:
    for name, f in SCENARIOS.items():
        print(f"{name:12} {' '.join(f.__doc__.split())}")
    sys.exit()
if os.path.realpath(home) == os.path.realpath(os.path.expanduser("~/.portal")):
    sys.exit("this restarts Portal and swaps its guest images: use a test home")
baseline = json.load(open(opts.check)) if opts.check else {}

# Swapping images: the home gets its own back, whatever happens.
if "," in opts.portal + (opts.against or ""):
    own = tempfile.mkdtemp(prefix="portal-bench-images-")
    for file in KEPT:
        os.makedirs(os.path.dirname(f"{own}/{file}"), exist_ok=True)
        shutil.copyfile(f"{home}/images/{file}", f"{own}/{file}")
    if opts.against and not all("," in b for b in (opts.portal, opts.against)):
        sys.exit("give both builds their guest images, or neither")
    atexit.register(lambda: (install(own), shutil.rmtree(own)))
signal.signal(signal.SIGTERM, lambda *_: sys.exit(1))

def busy(when):
    load = os.getloadavg()[0]
    if load > os.cpu_count():
        print(f"note: this Mac was busy {when} the run (load {load:.0f}, {os.cpu_count()} cores): "
              "trust the change more than the times, and the tails not at all")


busy("before")
before, now = {}, {}
for n in range(opts.passes):
    order = [(opts.portal, now)] + ([(opts.against, before)] if opts.against else [])
    for build, into in order if n % 2 else reversed(order):
        one_pass(build, into)
table(before or baseline, now)
busy("after")
if opts.raw:
    for label, samples in ("before", before), ("now", now):
        for name, values in samples.items():
            print(f"{label:7}{name}: " + " ".join(f"{v:.0f}" for v in values))
medians = {name: st.median(values) for name, values in now.items()}
if opts.save:
    os.makedirs(os.path.dirname(os.path.abspath(opts.save)), exist_ok=True)
    json.dump(medians, open(opts.save, "w"), indent=1)
slower = [n for n, v in medians.items() if n in baseline and v > baseline[n] * 1.25 and v > baseline[n] + 3]
for name in slower:
    print(f"SLOWER  {name}: {baseline[name]:.1f} -> {medians[name]:.1f}")
sys.exit(1 if slower else 0)
