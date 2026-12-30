# /// script
# requires-python = ">=3.10"
# dependencies = ["psutil>=6"]
# ///
"""Offline release CLI audit. Run `uv run scripts/perf.py --help` (Unix)."""
import argparse
import errno
import fcntl
import json
import math
import os
from pathlib import Path
import pty
import re
import select
import signal
import struct
import subprocess
import sys
import tempfile
import termios
from time import perf_counter as now, time_ns

import psutil

FRAME = b"\x1b[?2026l"  # synchronized update finished


def report(name, samples):
    samples = sorted(samples)
    ranks = [samples[math.ceil(p * len(samples)) - 1] for p in (.50, .95, .99, 1)]
    print(f"{name:24s} {len(samples):5d}" + "".join(f" {x:9.4f}" for x in ranks), flush=True)


class Terminal:
    def __init__(self, binary, home, theme, stream=False):
        env = {k: v for k, v in os.environ.items()
               if not k.startswith('CHICKEN_') or k == 'CHICKEN_SANDBOX_ACTIVE'}
        env.update(TERM='xterm-256color', CHICKEN_HOME=home, CHICKEN_FAKE_MIC='1')
        if theme == 'fixed':
            env['CHICKEN_THEME'] = 'dark'
        self.stream = stream
        self.home = Path(home)
        args = [binary, '--demo', '--no-mcp']
        if stream:
            env['CHICKEN_PERF_PTY'] = '1'
            args = [binary, '--ignored', '--nocapture', '--exact', 'perf::stream_latency']
        self.reply = theme == 'reply'
        self.start = now()
        self.pid, self.fd = pty.fork()
        if not self.pid:
            try:
                fcntl.ioctl(0, termios.TIOCSWINSZ, struct.pack('HHHH', 40, 120, 0, 0))
                os.execve(binary, args, env)
            except OSError as error:
                os.write(2, str(error).encode())
            finally:
                os._exit(127)
        self.pending = b''

    def read(self, deadline):
        remaining = deadline - now()
        if remaining <= 0 or not select.select([self.fd], [], [], remaining)[0]:
            raise TimeoutError(self.pending[-300:])
        try:
            data = os.read(self.fd, 65536)
        except OSError as e:
            if e.errno != errno.EIO:
                raise
            data = b''
        if not data:
            raise EOFError(self.pending[-300:])
        self.pending += data
        if self.reply and b'\x1b[?996n' in self.pending:
            os.write(self.fd, b'\x1b[?997;1n\x1b]11;rgb:0000/0000/0000\x07')
            self.reply = False

    def until(self, marker):
        deadline = now() + 35
        while marker not in self.pending:
            self.read(deadline)
        self.pending = self.pending.split(marker, 1)[1]
        return now()

    def phase(self, name, seconds):
        proc = psutil.Process(self.pid)
        before = proc.cpu_times()
        start = now()
        deadline = start + seconds
        while now() < deadline:
            try:
                self.read(deadline)
            except TimeoutError:
                break
        elapsed = now() - start
        after = proc.cpu_times()
        cpu = after.user - before.user + after.system - before.system
        print(f'{name}: {100 * cpu / elapsed:.2f}% CPU, {proc.memory_info().rss/2**20:.2f} MiB RSS, '
              f'{self.pending.count(FRAME)} frames / {elapsed:.2f}s', flush=True)
        self.pending = b''

    def exercise(self):
        self.phase('intro', 2)
        self.phase('idle', 3)
        times = []
        for _ in range(100):
            for key in (b'x', b'\x7f'):
                t = now()
                os.write(self.fd, key)
                times.append((self.until(FRAME) - t) * 1000)
        report('key to frame (ms)', times)
        os.write(self.fd, b'\x12')  # Ctrl+R
        self.until(b'REC')
        self.until(FRAME)
        self.phase('fake mic meter', 4)
        os.write(self.fd, b'\x12')
        self.until(b'Audio')
        os.write(self.fd, b'go\r')
        self.until(b'Thirteen')  # scripted final response at ~30 words/s
        self.until(FRAME)
        self.phase('streaming prose', 1.4)
        self.until(b'\x1b]9;4;0;\x07')  # progress hidden

    def stream_latency(self):
        proc = psutil.Process(self.pid)
        before = proc.cpu_times()
        start = now()
        os.write(self.fd, b'go\r')
        deadline = now() + 30
        frames = []
        # Match only inside a completed synchronized frame, never on cursor or
        # spinner traffic. A diff may color adjacent letters separately.
        done = False
        while not done:
            self.read(deadline)
            received = time_ns()
            done = b'\x1b]9;4;0;\x07' in self.pending
            while FRAME in self.pending:
                frame, self.pending = self.pending.split(FRAME, 1)
                frames.append((received, re.sub(rb'\x1b\[[0-9;:]*m', b'', frame)))
        elapsed = now() - start
        after = proc.cpu_times()
        cpu = after.user - before.user + after.system - before.system
        print(f'stream: {100 * cpu / elapsed:.2f}% CPU, {proc.memory_info().rss/2**20:.2f} MiB RSS, '
              f'{len(frames)} frames / {elapsed:.2f}s', flush=True)
        groups = {}
        for name, word, sent in json.loads((self.home / 'sent.json').read_text()):
            seen = next((t for t, frame in frames if word.encode() in frame), None)
            if seen is None or seen < sent:
                raise RuntimeError(f'missing or premature word: {word}')
            groups.setdefault(name, []).append((seen - sent) / 1e6)
        for name, values in groups.items():
            if len(values) >= 100:
                report(name, values)
            else:
                print(f'{name}: n={len(values)}, mean {sum(values)/len(values):.3f} ms, '
                      f'max {max(values):.3f} ms')

    def run(self, exercise=False):
        try:
            startup = self.until(FRAME) - self.start
            if self.stream:
                self.stream_latency()
            if exercise:
                self.exercise()
            t = now()
            os.write(self.fd, b'\x04\x04')  # Ctrl+D twice to quit
            try:
                while True:
                    self.read(t + 5)
            except EOFError:
                pass
            _, status = os.waitpid(self.pid, 0)
            self.pid = None
            shutdown = now() - t
            if status:
                raise RuntimeError((status, self.pending[-300:]))
            return startup * 1000, shutdown * 1000
        finally:
            os.close(self.fd)
            if self.pid:
                try:
                    os.kill(self.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                os.waitpid(self.pid, 0)


def workloads(suite):
    streamed = False
    build = subprocess.run(['cargo', 'test', '--release', '-p', 'chicken-cli', '-p', 'chicken-core',
                            '--lib', '--bin', 'chicken', '--no-run', '--message-format=json-render-diagnostics'],
                           stdout=subprocess.PIPE, check=True, text=True)
    for line in build.stdout.splitlines():
        artifact = json.loads(line)
        binary = artifact.get('executable')
        if not binary or not artifact['profile']['test']:
            continue
        if suite in ('all', 'stream') and artifact['target']['name'] == 'chicken':
            with tempfile.TemporaryDirectory() as home:
                Terminal(binary, home, 'fixed', stream=True).run()
            streamed = True
        if suite == 'stream':
            continue
        tests = subprocess.check_output([binary, '--ignored', '--list'], text=True)
        for name in tests.splitlines():
            if '::perf_' not in name:
                continue
            name = name.removesuffix(': test')
            # Fresh process per workload, so peak RSS isn't inherited from earlier tests.
            with tempfile.TemporaryFile('w+') as out:
                with subprocess.Popen([binary, '--exact', name, '--ignored', '--nocapture', '--quiet'],
                                      stdout=out) as proc:
                    _, status, usage = os.wait4(proc.pid, 0)
                    proc.returncode = os.waitstatus_to_exitcode(status)
                out.seek(0)
                data = out.read()
            if status or 'PERF ' not in data:
                raise RuntimeError((name, data[-500:]))
            scale = 2**20 if sys.platform == 'darwin' else 1024
            print(f'{name}: {usage.ru_maxrss / scale:.2f} MiB peak RSS, '
                  f'{1000*(usage.ru_utime + usage.ru_stime):.2f} ms CPU')
            for row in data.splitlines():
                if row.startswith('PERF '):
                    _, metric, samples = row.split(' ', 2)
                    values = [ns/1e6 for ns in json.loads(samples)]
                    if len(values) == 1:
                        print(f'{metric}: {values[0]:.3f} ms')
                    else:
                        report(metric, values)
    if suite in ('stream', 'all') and not streamed:
        raise RuntimeError('missing CLI test executable')


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('--binary', type=Path, help='use this CLI instead of building one for PTY tests')
    parser.add_argument('-n', type=int, default=100, help='launches per theme mode')
    parser.add_argument('--skip-demo', action='store_true', help='only measure launch and exit')
    parser.add_argument('--suite', choices=['pty', 'rust', 'stream', 'all'], default='all')
    args = parser.parse_args()
    if args.n < 100:
        print('Note: p99 below 100 samples is the maximum.', file=sys.stderr)
    if args.n < 1:
        parser.error('-n must be positive')
    print('latency (ms)                 n       p50       p95       p99       max', flush=True)
    if args.suite != 'pty':
        workloads(args.suite)
    if args.suite in ('rust', 'stream'):
        return
    if args.binary is None:
        subprocess.run(['cargo', 'build', '--release', '-p', 'chicken-cli'], check=True)
        args.binary = Path(os.getenv('CARGO_TARGET_DIR', 'target')) / 'release/chicken'
    binary = str(args.binary.resolve(strict=True))
    with tempfile.TemporaryDirectory() as home:
        for theme in ('fixed', 'reply', 'silent'):
            Terminal(binary, home, theme).run()  # warm OS caches
            runs = [Terminal(binary, home, theme).run() for _ in range(args.n)]
            report('start ' + theme, [s for s, _ in runs])
            report('exit ' + theme, [e for _, e in runs])
        if not args.skip_demo:
            Terminal(binary, home, 'fixed').run(exercise=True)


if __name__ == '__main__':
    main()
