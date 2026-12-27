#!/usr/bin/env python3
"""Measures the time and memory that Touchdown itself uses, with everything the model does left out.

A small local server plays the model, so this needs no key and costs nothing. Give two programs to
compare them: their runs alternate, so other work on the computer slows both alike.

    python3 bench/speed.py target/release/touchdown --repo ~/some/large/project
    python3 bench/speed.py old new --repo ~/some/large/project --runs 7

The project is changed (its .brain folder is made anew, one file is touched), so give it a copy.
"""
import argparse, fcntl, http.server, json, os, pathlib, pty, random, select, shutil, statistics, struct, subprocess, sys, tempfile, termios, threading, time

script = []  # what the model says next
came = []  # when each request arrived
sent = []  # when each answer was finished


class Model(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def do_GET(self):
        body = json.dumps({"object": "list", "data": [{"id": "test-model", "object": "model"}]}).encode()
        self.send_response(200)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_POST(self):
        self.rfile.read(int(self.headers.get("content-length", 0)))
        came.append(time.perf_counter())
        say = script.pop(0) if script else "done"
        self.send_response(200)
        self.send_header("content-type", "text/event-stream")
        self.end_headers()
        line = lambda v: f"data: {v}\n\n".encode()
        part = lambda delta, why=None: line(json.dumps({"choices": [{"index": 0, "delta": delta, "finish_reason": why}]}))
        if isinstance(say, tuple):
            name, args = say
            call = {"index": 0, "id": f"c{len(came)}", "function": {"name": name, "arguments": json.dumps(args)}}
            out = [part({"tool_calls": [call]}), part({}, "tool_calls")]
        else:
            out = [part({"content": say[i : i + 5]}) for i in range(0, len(say), 5)] + [part({}, "stop")]
        out.append(line("[DONE]"))
        # In lumps, so that this server is not what is measured.
        for i in range(0, len(out), 200):
            self.wfile.write(b"".join(out[i : i + 200]))
        sent.append(time.perf_counter())


def timed(cmd, env, cwd):
    """Runs a program. Returns seconds, seconds of processor time, and the most memory it had in MiB."""
    began = time.perf_counter()
    p = subprocess.Popen(cmd, env=env, cwd=cwd, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
    error = p.stderr.read()
    _, status, used = os.wait4(p.pid, 0)
    took = time.perf_counter() - began
    p.returncode = status
    assert status == 0, error.decode()
    return took, used.ru_utime + used.ru_stime, used.ru_maxrss / (1 << 20 if sys.platform == "darwin" else 1 << 10)


def ask(binary, env, cwd, says, *more):
    """One request without a window. Returns what `timed` does, and the seconds between an answer and the next request."""
    script[:] = says
    came.clear(), sent.clear()
    all = timed([binary, "run", "-m", "work:test-model", "--check", "", "-q", *more, "go"], env, cwd)
    assert len(came) == len(says) + (says[-1] != "done"), came
    return all, [c - s for s, c in zip(sent, came[1:])]


def window(binary, env, cwd, answer):
    """Shows one long answer in a terminal. Returns seconds of processor time and MiB."""
    script[:] = [answer]
    came.clear(), sent.clear()
    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(cwd)
        os.execve(binary, [binary, "-m", "work:test-model", "--check", ""], env)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 40, 120, 0, 0))

    def draw(seconds, until=b"\0"):
        end, seen = time.time() + seconds, b""
        while time.time() < end and until not in seen:
            if select.select([fd], [], [], 0.05)[0]:
                seen = seen[-4000:] + os.read(fd, 65536)
        return until in seen

    draw(1.5)
    os.write(fd, b"go")
    draw(0.2)
    os.write(fd, b"\r")
    assert draw(120, b"THE-END"), "the answer never came"
    draw(0.3)
    os.write(fd, b"\x03")
    draw(0.3)
    os.write(fd, b"\x03")
    draw(1)
    _, _, used = os.wait4(pid, 0)
    os.close(fd)
    return used.ru_utime + used.ru_stime, used.ru_maxrss / (1 << 20 if sys.platform == "darwin" else 1 << 10)


def conversation(folder, id, size):
    """A saved conversation of about this many bytes."""
    r = random.Random(1)
    lines = [{"type": "start", "time": 1, "system": "You help."}, {"type": "turn", "id": "1", "text": "look"}, {"type": "message", "message": {"role": "user", "text": "look"}}]
    n = 0
    while n < size:
        text = "".join(f"{i}\tlet {r.choice('abcdef')}{r.randrange(9999)} = \"{r.random()}\";\n" for i in range(200))
        n += len(text)
        call = {"id": f"x{n}", "name": "read_file", "arguments": json.dumps({"path": f"a{n}.rs"})}
        lines.append({"type": "message", "message": {"role": "assistant", "text": "I look.", "calls": [call]}})
        lines.append({"type": "message", "message": {"role": "tool", "id": f"x{n}", "name": "read_file", "text": text}})
    lines.append({"type": "message", "message": {"role": "assistant", "text": "Seen."}})
    (folder / f"{id}.jsonl").write_text("".join(json.dumps(l) + "\n" for l in lines))


def main():
    a = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    a.add_argument("binaries", nargs="+")
    a.add_argument("--repo", required=True, help="a copy of a large project")
    a.add_argument("--runs", type=int, default=5)
    a.add_argument("--only", default="", help="only the parts whose name contains this")
    a.add_argument("--word", default="from_utf8_lossy", help="a name that the project defines and uses")
    o = a.parse_args()
    repo = pathlib.Path(o.repo).resolve()
    binaries = [str(pathlib.Path(b).resolve()) for b in o.binaries]
    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Model)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    results = {}

    def note(name, which, value):
        results.setdefault(name, [[] for _ in binaries])[which].append(value)

    def wanted(part):
        return o.only in part

    with tempfile.TemporaryDirectory(prefix="td-speed-") as tmp:
        env = {k: v for k, v in os.environ.items() if not any(s in k.upper() for s in ("KEY", "TOKEN", "SECRET"))}
        env.update(TOUCHDOWN_HOME=tmp + "/home", TERM="xterm-256color")
        login = [binaries[0], "login", "work", "--url", f"http://127.0.0.1:{server.server_port}/v1"]
        subprocess.run(login, env=env, input="\n", text=True, capture_output=True, check=True)
        small = pathlib.Path(tmp) / "small"
        small.mkdir()
        (small / "a.txt").write_text("x\n")
        some = next(p for p in repo.rglob("*.rs") if p.stat().st_size > 5000) if any(repo.rglob("*.rs")) else next(p for p in repo.rglob("*") if p.is_file())
        big = pathlib.Path(tmp) / "small" / "big.log"
        big.write_text("".join(f"line {i} of a long file\n" for i in range(400_000)))
        subprocess.run([binaries[0], "brain"], env=env, cwd=small, capture_output=True, check=True)
        sessions = small / ".brain" / "sessions"
        sessions.mkdir(exist_ok=True)

        for run in range(-1, o.runs):
            for i in range(len(binaries)) if run % 2 else reversed(range(len(binaries))):
                b = binaries[i]
                # The first round only warms up the computer's own caches.
                keep = (lambda n, v: note(n, i, v)) if run >= 0 else (lambda n, v: None)
                if wanted("version"):
                    keep("version: ms", timed([b, "--version"], env, small)[0] * 1000)
                if wanted("map"):
                    shutil.rmtree(repo / ".brain", ignore_errors=True)
                    t = timed([b, "brain"], env, repo)
                    keep("map, first time: s", t[0])
                    keep("map, first time: processor s", t[1])
                    keep("map, first time: MiB", t[2])
                    t = timed([b, "brain"], env, repo)
                    keep("map, nothing changed: s", t[0])
                    keep("map, nothing changed: MiB", t[2])
                    some.write_bytes(some.read_bytes() + b"\n")
                    keep("map, one file changed: s", timed([b, "brain"], env, repo)[0])
                if wanted("tools"):
                    says = [("search", {"pattern": "nothing_has_this_name"}), ("search", {"pattern": o.word}), ("search", {"pattern": r"fn \w+_utf8\w*\("}), ("search", {"pattern": "Copyright", "ignore_case": True}), ("find_symbol", {"name": o.word}), ("list_files", {"glob": "**/*.toml"}), "done"]
                    t, gaps = ask(b, env, repo, says)
                    for name, g in zip(("search, no match", "search, a name", "search, a pattern", "search, any case", "find_symbol", "list_files"), gaps):
                        keep(f"tools, {name}: ms", g * 1000)
                    keep("tools, whole run: MiB", t[2])
                if wanted("big file"):
                    t, gaps = ask(b, env, small, [("read_file", {"path": "big.log", "offset": 300_000}), "done"])
                    keep("big file, read: ms", gaps[0] * 1000)
                if wanted("sessions"):
                    for n in range(100):
                        if not (sessions / f"{1000 + n}-1.jsonl").exists():
                            conversation(sessions, f"{1000 + n}-1", 1_000_000)
                    t, _ = ask(b, env, small, ["done"], "--session", "last")
                    keep("sessions, start with 100 of 1 MB: s", t[0])
                    keep("sessions, start with 100 of 1 MB: MiB", t[2])
                    for f in sessions.iterdir():
                        f.unlink()
                if wanted("long"):
                    for f in sessions.iterdir():
                        f.unlink()
                    conversation(sessions, "1000-1", 800_000)
                    t, gaps = ask(b, env, small, [("list_files", {"path": "."})] * 20 + ["done"], "--session", "1000-1")
                    keep("long conversation of 800 KB, one step: ms", statistics.median(gaps) * 1000)
                    keep("long conversation of 800 KB: MiB", t[2])
                    for f in sessions.iterdir():
                        f.unlink()
                if wanted("window"):
                    words = "some words of `code` and **more** text " * 7500
                    for name, text in (("one line", words), ("many lines", words.replace("text ", "text\n"))):
                        cpu, mem = window(b, env, small, text + "\nTHE-END\n")
                        keep(f"window, 300 KB in {name}: processor s", cpu)
                        keep(f"window, 300 KB in {name}: MiB", mem)
            print(f"round {run + 2} of {o.runs + 1}", file=sys.stderr)
    shutil.rmtree(repo / ".brain", ignore_errors=True)
    print(f"{'middle (lowest to highest)':<52}" + "".join(f"{pathlib.Path(b).name[:12]:>30}" for b in binaries))
    for name, all in results.items():
        print(f"{name:<52}" + "".join(f"{f'{statistics.median(v):.4g} ({min(v):.4g} to {max(v):.4g})':>30}" for v in all))


if __name__ == "__main__":
    main()
