#!/usr/bin/env python3
"""Simulate machines on separate internet connections with Docker.

Every scenario gets its own networks and its own web server. The server has one
speed-limited line per network, which stands in for the internet connection of
the machine on that network. Machines on different networks cannot reach each
other. Copying between machines on the same network is not limited.

    python3 test/lab.py                 run every scenario
    python3 test/lab.py apart live      run some of them
    python3 test/lab.py --mb 300        use a larger file
"""

import argparse
import json
import subprocess
import sys
import threading
import time

HOST = "files.test"
lock = threading.Lock()


def sh(*cmd, check=True):
    r = subprocess.run(cmd, capture_output=True, text=True)
    if check and r.returncode:
        raise RuntimeError(f"{' '.join(cmd[:6])}...: {r.stderr.strip()[-400:]}")
    return r.stdout.strip()


class Lab:
    def __init__(self, name, index, args):
        self.name, self.index, self.args = name, index, args
        self.nets, self.boxes, self.jobs = {}, [], {}
        self.t0 = time.time()

    def log(self, text):
        with lock:
            print(f"[{self.name:>8} {time.time() - self.t0:5.1f}s] {text}", flush=True)

    def id(self, x):
        return f"braid-lab-{self.name}-{x}"

    def network(self, name):
        n = len(self.nets)
        self.nets[name] = f"10.231.{self.index * 8 + n}"
        sh("docker", "network", "create", "--subnet", self.nets[name] + ".0/24", self.id(name))

    def origin(self, lines):
        """Start the web server with one line of the given Mbps per network."""
        box = self.id("origin")
        self.boxes.append(box)
        first, *rest = lines
        alias = ["--network-alias", HOST]
        sh("docker", "run", "-d", "--name", box, "--cap-add", "NET_ADMIN", "--network", self.id(first), *alias,
           "braid-lab-origin")
        for n in rest:
            sh("docker", "network", "connect", "--alias", HOST, self.id(n), box)
        size = self.args.mb * 1000 * 1000
        sh("docker", "exec", box, "sh", "-c", f"head -c {size} /dev/urandom > /usr/share/nginx/html/game.bin")
        self.sum = sh("docker", "exec", box, "sha256sum", "/usr/share/nginx/html/game.bin").split()[0]
        for n, mbps in lines.items():
            self.line(n, mbps)

    def line(self, net, mbps, delay=20):
        """Set the speed of a line. 0 cuts it off.

        The limit is in packets and holds about 150 ms of traffic, like a
        typical router. A larger one would add that much delay when busy.
        """
        shape = f"rate {mbps}mbit delay {delay}ms" if mbps else "loss 100%"
        sh("docker", "exec", self.id("origin"), "sh", "-c",
           f"dev=$(ip -o -4 addr | grep '{self.nets[net]}\\.' | awk '{{print $2}}'); "
           f"tc qdisc replace dev $dev root netem {shape} limit {max(100, mbps * 13)}")

    def machine(self, name, net):
        box = self.id(name)
        self.boxes.append(box)
        sh("docker", "run", "-d", "--name", box, "--hostname", name, "--network", self.id(net), "braid-lab-machine")
        for _ in range(100):
            if sh("docker", "exec", box, "wget", "-qO-", "http://127.0.0.1:7717/api/state", check=False):
                return
            time.sleep(0.1)
        raise RuntimeError(f"{name} did not start: {sh('docker', 'logs', box)}")

    def move(self, name, frm, to):
        if to:
            sh("docker", "network", "connect", self.id(to), self.id(name))
        if frm:
            sh("docker", "network", "disconnect", self.id(frm), self.id(name))

    def post(self, name, path, body):
        out = subprocess.run(
            ["docker", "exec", self.id(name), "wget", "-qO-", "--header", "x-braid: 1", "--header",
             "content-type: application/json", "--post-data", json.dumps(body), f"http://127.0.0.1:7717/api/{path}"],
            capture_output=True, text=True)
        if out.returncode:
            raise RuntimeError(f"{name}: {path} failed: {out.stderr}")
        return json.loads(out.stdout)

    def job(self, name):
        s = json.loads(sh("docker", "exec", self.id(name), "wget", "-qO-", "http://127.0.0.1:7717/api/state"))
        return s["jobs"][0]

    def add(self, name, text=f"http://{HOST}/game.bin"):
        r = self.post(name, "add", {"text": text})
        if r["failed"]:
            raise RuntimeError(r["failed"][0]["error"])
        self.jobs[name] = r["added"][0]

    def tickets(self, lead, n):
        return self.post(lead, f"jobs/{self.jobs[lead]}/tickets", {"helpers": n})["tickets"]

    def wait(self, what, test, limit=240):
        end = time.time() + limit
        while not test():
            if time.time() > end:
                raise RuntimeError(f"timed out waiting for {what}")
            time.sleep(0.15)

    def finish(self, lead="lead"):
        self.wait("the download to finish", lambda: self.job(lead)["done"])

    def verify(self, lead="lead"):
        got = sh("docker", "exec", self.id(lead), "sha256sum", "/files/game.bin").split()[0]
        if got != self.sum:
            raise RuntimeError("THE FILE IS DAMAGED")

    def covered(self, *names):
        """How much of the file the machines hold between them."""
        maps = [self.job(n)["map"] for n in names]
        cells = [any(m[i].isdigit() for m in maps) for i in range(len(maps[0]))]
        return sum(cells) / len(cells)

    def used(self, *names):
        return sum(self.job(n)["netTotal"] for n in names) / 1e6

    def close(self):
        for b in self.boxes:
            sh("docker", "rm", "-f", "-v", b, check=False)
        for n in self.nets:
            sh("docker", "network", "rm", self.id(n), check=False)


def alone(l):
    """One machine on its own, for comparison."""
    l.network("home")
    l.origin({"home": l.args.mbps})
    l.machine("lead", "home")
    t = time.time()
    l.add("lead")
    l.finish()
    secs = time.time() - t
    l.verify()
    return {"seconds": secs, "downloaded": l.used("lead")}


def apart(l):
    """Two machines that cannot reach each other until the helper comes home."""
    l.network("home")
    l.network("hotspot")
    l.origin({"home": l.args.mbps, "hotspot": l.args.mbps})
    l.machine("lead", "home")
    l.machine("helper", "hotspot")
    t = time.time()
    l.add("lead")
    l.add("helper", l.tickets("lead", 1)[0])
    ping = sh("docker", "exec", l.id("helper"), "sh", "-c", f"nc -z -w 2 {l.nets['home']}.3 7718 && echo yes || echo no")
    if ping != "no":
        raise RuntimeError("the machines can reach each other, so this test proves nothing")
    l.log("downloading on separate networks, with no contact")
    l.wait("the halves to meet", lambda: l.covered("lead", "helper") >= 0.97)
    l.log(f"halves met: lead {l.job('lead')['have'] / 1e6:.0f} MB, helper {l.job('helper')['have'] / 1e6:.0f} MB")
    m = time.time()
    l.move("helper", "hotspot", "home")
    l.log("helper moved to the home network")
    l.finish()
    secs, merge = time.time() - t, time.time() - m
    l.verify()
    return {"seconds": secs, "merge": merge, "copied": l.job("lead")["lanInTotal"] / 1e6,
            "downloaded": l.used("lead", "helper")}


def live(l):
    """Separate internet connections, but the same local network throughout."""
    l.network("home")
    l.network("hotspot")
    l.network("lan")
    l.origin({"home": l.args.mbps, "hotspot": l.args.mbps})
    l.machine("lead", "home")
    l.machine("helper", "hotspot")
    l.move("lead", None, "lan")
    l.move("helper", None, "lan")
    t = time.time()
    l.add("lead")
    l.add("helper", l.tickets("lead", 1)[0])
    l.finish()
    secs = time.time() - t
    l.verify()
    return {"seconds": secs, "copied": l.job("lead")["lanInTotal"] / 1e6, "downloaded": l.used("lead", "helper")}


def both(l):
    """One machine using two internet connections at once, no helper."""
    l.network("home")
    l.network("hotspot")
    l.origin({"home": l.args.mbps, "hotspot": l.args.mbps})
    l.machine("lead", "home")
    l.move("lead", None, "hotspot")
    s = json.loads(sh("docker", "exec", l.id("lead"), "wget", "-qO-", "http://127.0.0.1:7717/api/state"))["settings"]
    nets = json.loads(sh("docker", "exec", l.id("lead"), "wget", "-qO-", "http://127.0.0.1:7717/api/networks"))
    s["via"] = [n["name"] for n in nets]
    l.post("lead", "settings", s)
    t = time.time()
    l.add("lead")
    l.finish()
    secs = time.time() - t
    l.verify()
    return {"seconds": secs, "downloaded": l.used("lead")}


def rough(l):
    """Mobile data that changes speed, drops out, and a crash on each side."""
    l.network("home")
    l.network("hotspot")
    l.origin({"home": l.args.mbps, "hotspot": l.args.mbps})
    l.machine("lead", "home")
    l.machine("helper", "hotspot")
    t = time.time()
    l.add("lead")
    l.add("helper", l.tickets("lead", 1)[0])
    for wait, mbps in [(4, 5), (4, 0), (5, 30)]:
        time.sleep(wait)
        l.line("hotspot", mbps, 60)
        l.log(f"hotspot now at {mbps} Mbps")
    time.sleep(4)
    before = l.job("helper")["have"]
    sh("docker", "kill", l.id("helper"))
    sh("docker", "start", l.id("helper"))
    time.sleep(1)
    after = l.job("helper")["have"]
    l.log(f"helper crashed with {before / 1e6:.0f} MB and came back with {after / 1e6:.0f} MB")
    if after < before - 15e6:
        raise RuntimeError("too much progress was lost in the crash")
    l.wait("the halves to meet", lambda: l.covered("lead", "helper") >= 0.9)
    l.move("helper", "hotspot", "home")
    time.sleep(1)
    sh("docker", "kill", l.id("lead"))
    sh("docker", "start", l.id("lead"))
    l.log("lead crashed and restarted during the merge")
    l.finish()
    secs = time.time() - t
    l.verify()
    return {"seconds": secs}


SCENARIOS = {f.__name__: f for f in (alone, apart, live, both, rough)}


def run(scenario, name, index, args, results):
    l = Lab(name, index, args)
    l.close()
    for n in ("home", "hotspot", "lan"):
        sh("docker", "network", "rm", l.id(n), check=False)
    for b in ("origin", "lead", "helper"):
        sh("docker", "rm", "-f", "-v", l.id(b), check=False)
    try:
        results[name] = SCENARIOS[scenario](l)
        l.log("ok, file verified")
    except Exception as e:
        l.log(f"FAILED: {e}")
        for b in l.boxes[1:]:
            l.log(f"{b} log: {sh('docker', 'logs', '--tail', '5', b, check=False)}")
        results[name] = None
    finally:
        l.close()


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("scenario", nargs="*", choices=[[], *SCENARIOS], help="default: all")
    p.add_argument("--mb", type=int, default=120, help="file size in MB")
    p.add_argument("--mbps", type=int, default=20, help="speed of each internet line")
    p.add_argument("--no-build", action="store_true")
    args = p.parse_args()
    if not args.no_build:
        for target in ("machine", "origin"):
            sh("docker", "build", "-q", "-f", "test/Dockerfile", "--target", target, "-t", f"braid-lab-{target}", ".")
    chosen, results = args.scenario or list(SCENARIOS), {}
    # Naming a scenario more than once runs it that often.
    names = [n + str(chosen[:i].count(n) + 1) * (n in chosen[:i]) for i, n in enumerate(chosen)]
    threads = [threading.Thread(target=run, args=(c, n, i, args, results)) for i, (c, n) in enumerate(zip(chosen, names))]
    [t.start() for t in threads]
    [t.join() for t in threads]

    print(f"\n{args.mb} MB file, {args.mbps} Mbps per internet line")
    base = (results.get("alone") or {}).get("seconds")
    for n in names:
        r = results[n]
        if r is None:
            print(f"  {n:<8} FAILED")
            continue
        line = f"  {n:<8} {r['seconds']:6.1f} s"
        if base and n.rstrip("0123456789") in ("apart", "live", "both"):
            line += f"   {base / r['seconds']:.2f}x as fast"
        if "merge" in r:
            line += f"   merge took {r['merge']:.1f} s"
        if "copied" in r:
            line += f"   {r['copied']:.0f} MB copied locally"
        if "downloaded" in r:
            line += f"   {r['downloaded'] / args.mb * 100 - 100:.1f}% downloaded twice"
        print(line)
    sys.exit(any(r is None for r in results.values()))


if __name__ == "__main__":
    main()
