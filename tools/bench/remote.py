#!/usr/bin/env python3.14
"""Drive a `BENCH_SCENARIO=remote` bench build from the host.

The firmware side is `fw-common/src/bench_remote.rs`: one command line in,
one `remote:` reply out, and an optional dump of the frame the panel was
last given. This tool holds the serial port open in a background session,
because every shell call is a separate process and reopening the port can
reset the device, and sends that session one command per call:

    tools/bench/remote.py start --port /dev/cu.usbmodemXXXX
    tools/bench/remote.py key next
    tools/bench/remote.py tap 240 678
    tools/bench/remote.py fb -o page.png
    tools/bench/remote.py stop          # release the port before flashing

Each call prints the device's reply as one JSON line and exits 0 only when
the device answered `ok=1`. `--port` also takes the unix socket or pty that
eink-qemu exposes for the emulated USB console.

A reTerminal Sticky's port is a UART bridge, so start its session with
`--uart-bridge`. `reset` then restarts the chip, which also wakes it.
"""

from __future__ import annotations

import argparse
import base64
import contextlib
import json
import os
import select
import signal
import socket
import stat
import struct
import sys
import termios
import time
import zlib
from pathlib import Path
from typing import Any

try:
    import fcntl
except ImportError:  # pragma: no cover - non-POSIX hosts cannot open the port.
    fcntl = None  # type: ignore[assignment]

PROTOCOL_VERSION = 1
DEFAULT_SESSION = Path("target/bench/remote")
BUTTONS = ("power", "back", "confirm", "previous", "next", "page-previous", "page-next")

# Seconds to wait for a reply. The firmware answers within its own ceilings
# (8 s for a settle, twice for one behind a render in flight), but counts
# them on its own clock, and an emulated device runs slower than the wall.
CLOCK_SLACK = 3.0
REPLY_MARGIN_S = 4.0
SETTLE_BUDGET_S = 16.0 * CLOCK_SLACK + REPLY_MARGIN_S
TAP_DEFAULT_MS = 60
# Firmware REMOTE_LIFT_GRACE_MS (2000 ms) + REMOTE_TAP_RESOLVE_MS (40 ms).
TAP_LIFT_OVERHEAD_S = 2.04
QUIET_BUDGET_S = 60.0 * CLOCK_SLACK + REPLY_MARGIN_S
FRAME_BUDGET_S = 90.0 * CLOCK_SLACK + REPLY_MARGIN_S
KEEPALIVE_S = 60.0
READY_TIMEOUT_S = 30.0
# A UART bridge's console speed. A USB console ignores it.
BAUD = termios.B115200
# How long RTS stays up to pull a bridge's EN line low.
RESET_PULSE_S = 0.1


class RemoteError(Exception):
    """The device did not give a usable answer."""


class FatalRemoteError(RemoteError):
    """An error retrying on the same port cannot recover from."""


def parse_reply(line: str) -> dict[str, Any] | None:
    """Parse one `remote:` line into its fields, or None for any other line."""
    text = line.strip()
    if not text.startswith("remote: "):
        return None
    words = text[len("remote: ") :].split()
    reply: dict[str, Any] = {}
    if words and "=" not in words[0]:
        reply["event"] = words.pop(0)
    for word in words:
        key, sep, value = word.partition("=")
        if not sep:
            continue
        reply[key] = _field(key, value)
    return reply


def _field(key: str, value: str) -> Any:
    if key in ("crc", "gcrc"):
        return int(value, 16)
    if key == "seq" and value == "?":
        return None
    try:
        return int(value)
    except ValueError:
        return value


class FrameCollector:
    """Rebuilds a frame from the `fb:` lines of one dump, and its gray from the `fg:` lines."""

    def __init__(self, seq: int) -> None:
        self.seq = seq
        self.planes: dict[str, list[bytes]] = {"fb:": [], "fg:": []}

    def feed(self, line: str) -> bool:
        """Take a line. True when it was a row of this dump."""
        words = line.strip().split()
        if len(words) != 4 or words[0] not in self.planes or words[1] != str(self.seq):
            return False
        rows = self.planes[words[0]]
        try:
            index = int(words[2])
        except ValueError as err:
            raise RemoteError(f"malformed frame row: {line.strip()!r}") from err
        if index != len(rows):
            raise RemoteError(f"frame row {index} arrived where {len(rows)} was due")
        if words[3] == "=":
            if not rows:
                raise RemoteError("the first frame row repeats a row that was not sent")
            rows.append(rows[-1])
        else:
            try:
                rows.append(base64.b64decode(words[3], validate=True))
            except ValueError as err:
                raise RemoteError(f"frame row {index} is not base64") from err
        return True

    def finish(self, reply: dict[str, Any]) -> tuple[int, int, bytes, bytes | None]:
        """Check the rows against the reply's size and checksums. Gray is None without `gcrc`."""
        width, height = reply.get("w"), reply.get("h")
        if (
            isinstance(width, bool)
            or isinstance(height, bool)
            or not isinstance(width, int)
            or not isinstance(height, int)
            or width <= 0
            or height <= 0
        ):
            raise RemoteError(f"the frame reply carries no valid size: {reply}")
        packed = self._plane("fb:", "crc", width, height, reply)
        if "gcrc" not in reply:
            if self.planes["fg:"]:
                raise RemoteError("gray rows arrived, and the reply has no checksum for them")
            return width, height, packed, None
        return width, height, packed, self._plane("fg:", "gcrc", width, height, reply)

    def _plane(self, tag: str, key: str, width: int, height: int, reply: dict[str, Any]) -> bytes:
        rows = self.planes[tag]
        name = "frame" if tag == "fb:" else "gray plane"
        if len(rows) != height:
            raise RemoteError(f"{name} has {len(rows)} rows, the reply says {height}")
        row_bytes = (width + 7) // 8
        if any(len(row) != row_bytes for row in rows):
            raise RemoteError(f"a {name} row is not {row_bytes} bytes wide")
        packed = b"".join(rows)
        crc = zlib.crc32(packed)
        if crc != reply.get(key):
            raise RemoteError(
                f"{name} checksum {crc:08x} does not match the device's {reply.get(key, 0):08x}"
            )
        return packed


# The 2-bit PNG level for a gray pixel, between black (0) and white (3). The
# darker of the two, as eink-qemu draws the UC8279's gray nearer black.
PNG_GRAY_LEVEL = 1


def encode_png(width: int, height: int, packed: bytes, gray: bytes | None = None) -> bytes:
    """A grayscale PNG from rows packed MSB first with a set bit for white.

    1-bit without `gray`. With it, 2-bit: a clear bit in `gray` is a gray pixel
    unless the frame has it black.
    """
    row_bytes = (width + 7) // 8
    if len(packed) != row_bytes * height or (gray is not None and len(gray) != len(packed)):
        raise ValueError("pixel data does not match the frame size")

    def chunk(kind: bytes, body: bytes) -> bytes:
        return (
            struct.pack(">I", len(body)) + kind + body + struct.pack(">I", zlib.crc32(kind + body))
        )

    if gray is None:
        depth, pixels = 1, packed
    else:
        depth, pixels = 2, _two_bit_rows(width, height, packed, gray)
    stride = len(pixels) // height
    scanlines = b"".join(
        b"\x00" + pixels[row * stride : (row + 1) * stride] for row in range(height)
    )
    header = struct.pack(">IIBBBBB", width, height, depth, 0, 0, 0, 0)
    return (
        b"\x89PNG\r\n\x1a\n"
        + chunk(b"IHDR", header)
        + chunk(b"IDAT", zlib.compress(scanlines, 9))
        + chunk(b"IEND", b"")
    )


def _two_bit_rows(width: int, height: int, packed: bytes, gray: bytes) -> bytes:
    """Both planes as 2-bit pixels, MSB first, each row padded with white."""
    row_bytes = (width + 7) // 8
    stride = (width * 2 + 7) // 8
    out = bytearray(b"\xff" * (stride * height))
    for row in range(height):
        for x in range(width):
            at, mask = row * row_bytes + x // 8, 0x80 >> (x % 8)
            if not packed[at] & mask:
                level = 0
            elif not gray[at] & mask:
                level = PNG_GRAY_LEVEL
            else:
                continue
            shift = 6 - 2 * (x % 4)
            index = row * stride + x // 4
            out[index] = out[index] & ~(3 << shift) | level << shift
    return bytes(out)


def command_line(seq: int, request: dict[str, Any]) -> str:
    """The wire line for a request. Raises ValueError for one the device would refuse."""
    op = request["op"]
    if op in ("state", "ping", "fb"):
        body = op
    elif op in ("key", "act"):
        body = f"{op} {_button(request)}"
    elif op == "hold":
        body = f"hold {_button(request)} {_number(request, 'ms', 1, 10_000)}"
    elif op == "tap":
        body = f"tap {_number(request, 'x', 0, 65_535)} {_number(request, 'y', 0, 65_535)}"
        if request.get("ms") is not None:
            body += f" {_number(request, 'ms', 1, 5_000)}"
    elif op == "quiet":
        body = "quiet"
        if request.get("ms") is not None:
            body += f" {_number(request, 'ms', 1, 30_000)}"
    else:
        raise ValueError(f"unknown command {op!r}")
    return f"@{seq} {body}\n"


def _button(request: dict[str, Any]) -> str:
    name = request.get("name")
    if name not in BUTTONS:
        raise ValueError(f"unknown button {name!r}; one of {' '.join(BUTTONS)}")
    return name


def _number(request: dict[str, Any], key: str, low: int, high: int) -> int:
    value = request.get(key)
    if isinstance(value, bool) or not isinstance(value, int) or not low <= value <= high:
        raise ValueError(f"{key} must be a whole number from {low} to {high}")
    return value


def reply_budget(request: dict[str, Any]) -> float:
    """Seconds to wait for this request's reply."""
    op = request["op"]
    if op in ("state", "ping"):
        return REPLY_MARGIN_S
    if op == "fb":
        return FRAME_BUDGET_S
    if op == "quiet":
        return (request.get("ms") or 1_500) / 1000 * CLOCK_SLACK + QUIET_BUDGET_S
    if op == "tap":
        ms = request.get("ms")
        held = (ms if ms is not None else TAP_DEFAULT_MS) / 1000
        return (held + TAP_LIFT_OVERHEAD_S) * CLOCK_SLACK + SETTLE_BUDGET_S
    held = (request.get("ms") or 0) / 1000 if op == "hold" else 0.0
    return held * CLOCK_SLACK + SETTLE_BUDGET_S


class Link:
    """The device end: a byte stream that carries its log and takes commands."""

    def __init__(self, fd: int, log: Any = None, uart_bridge: bool = False) -> None:
        self.fd = fd
        self.log = log
        self.uart_bridge = uart_bridge
        self.seq = 0
        self.restarted = False
        self._buffer = b""

    def lines(self, deadline: float) -> Any:
        """Yield the device's lines until `deadline`, logging each one."""
        final_poll = False
        while True:
            while b"\n" in self._buffer:
                raw, self._buffer = self._buffer.split(b"\n", 1)
                line = raw.decode("utf-8", errors="replace").rstrip("\r")
                if self.log is not None:
                    self.log.write(line + "\n")
                    self.log.flush()
                yield line
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                if final_poll:
                    return
                final_poll = True
                timeout = 0.0
            else:
                timeout = min(remaining, 0.2)
            ready, _, _ = select.select([self.fd], [], [], timeout)
            if not ready:
                if final_poll:
                    return
                continue
            try:
                chunk = os.read(self.fd, 65536)
            except OSError as err:
                raise FatalRemoteError(f"the port closed ({err})") from err
            if not chunk:
                raise FatalRemoteError("the port closed (device asleep, reset or unplugged?)")
            self._buffer += chunk

    def drain(self, seconds: float = 0.0) -> None:
        """Read and log whatever the device has sent, without a command in flight."""
        for line in self.lines(time.monotonic() + seconds):
            try:
                self._note_restart(line)
            except ValueError:
                continue

    def _note_restart(self, line: str) -> dict[str, Any] | None:
        reply = parse_reply(line)
        if reply is not None and reply.get("event") == "ready":
            self.restarted = True
            if reply.get("proto") != PROTOCOL_VERSION:
                raise FatalRemoteError(
                    f"the firmware speaks remote protocol {reply.get('proto')}, "
                    f"this tool speaks {PROTOCOL_VERSION}"
                )
        return reply

    def reset(self) -> None:
        """Restart the chip through a UART bridge's EN line, with GPIO0 let go."""
        if not self.uart_bridge:
            raise RemoteError("reset needs a session that was started with --uart-bridge")
        _set_modem_lines(self.fd, termios.TIOCM_RTS)
        time.sleep(RESET_PULSE_S)
        _set_modem_lines(self.fd, 0)
        if self.log is not None:
            self.log.write("host: reset through the bridge\n")

    def send(self, request: dict[str, Any]) -> dict[str, Any]:
        """Send one command and return its reply, with a frame when it asked for one."""
        next_seq = self.seq % 65_535 + 1
        line = command_line(next_seq, request)
        # Process already-buffered or readable lines (such as a `remote: ready`
        # read alongside the previous reply) before sending the next command.
        self.drain()
        self.seq = next_seq
        seq = next_seq
        frame = FrameCollector(seq) if request["op"] == "fb" else None
        # A restart since the last command is news, not a failure: the
        # device is back at its boot screen and this command still runs.
        restarted_earlier, self.restarted = self.restarted, False
        try:
            os.write(self.fd, line.encode())
        except OSError as err:
            raise FatalRemoteError(f"the port closed ({err})") from err
        for text in self.lines(time.monotonic() + reply_budget(request)):
            if frame is not None and frame.feed(text):
                continue
            reply = self._note_restart(text)
            if reply is None:
                continue
            if self.restarted:
                raise RemoteError("the device restarted before it answered")
            # A refusal with no number answers the only command in flight.
            if reply.get("seq") not in (seq, None) or "ok" not in reply:
                continue
            if frame is not None and reply.get("ok") == 1:
                reply["frame"] = frame.finish(reply)
            if restarted_earlier:
                reply["restarted"] = 1
            return reply
        raise RemoteError(f"no reply to {line.strip()!r} within {reply_budget(request):.0f} s")


def _set_modem_lines(fd: int, lines: int) -> None:
    """Set DTR and RTS in one request, so a bridge sees no state in between."""
    fcntl.ioctl(fd, termios.TIOCMSET, struct.pack("i", lines))


def open_port(path: str, uart_bridge: bool = False) -> int:
    """Open a serial device, a pty, or a unix socket (eink-qemu) for both directions.

    `uart_bridge` is for a port whose DTR and RTS drive GPIO0 and EN, as on the
    reTerminal Sticky. Both lines then stay down.
    """
    real = os.path.realpath(path)
    try:
        is_sock = stat.S_ISSOCK(os.stat(real).st_mode)
    except OSError as err:
        raise RemoteError(f"cannot open {path}: {err}") from err
    if is_sock:
        sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        try:
            sock.connect(real)
        except OSError as err:
            sock.close()
            raise RemoteError(f"cannot open {path}: {err}") from err
        return sock.detach()
    if fcntl is None:
        raise RemoteError("opening a serial port requires POSIX fcntl support")
    try:
        fd = os.open(real, os.O_RDWR | os.O_NOCTTY | os.O_NONBLOCK)
    except OSError as err:
        raise RemoteError(f"cannot open {path}: {err}") from err
    try:
        # On a bridge, DTR without RTS pulls GPIO0 low and RTS without DTR pulls
        # EN low. Opening the port raises both, which does neither.
        if uart_bridge:
            _set_modem_lines(fd, 0)
        # Raw 8N1 with no HUPCL, so closing the port leaves the lines alone.
        attrs = termios.tcgetattr(fd)
        attrs[0] = 0
        attrs[1] = 0
        attrs[2] = termios.CREAD | termios.CLOCAL | termios.CS8
        attrs[3] = 0
        attrs[4] = attrs[5] = BAUD
        termios.tcsetattr(fd, termios.TCSANOW, attrs)
        if uart_bridge:
            _set_modem_lines(fd, 0)
            os.set_blocking(fd, True)
            return fd
        # A USB console sends only while DTR is up, and RTS takes part in its
        # reset sequence. tools/bench/bench.py holds the same lines.
        try:
            fcntl.ioctl(fd, termios.TIOCMBIS, struct.pack("i", termios.TIOCM_DTR))
            fcntl.ioctl(fd, termios.TIOCMBIC, struct.pack("i", termios.TIOCM_RTS))
        except OSError:
            pass  # A pty has no modem lines.
        os.set_blocking(fd, True)
    except (OSError, termios.error) as err:
        os.close(fd)
        raise RemoteError(f"cannot open {path}: {err}") from err
    return fd


def wait_until_ready(link: Link, timeout: float) -> dict[str, Any]:
    """Ask for the state until the scenario answers. It starts 4 s after boot."""
    deadline = time.monotonic() + timeout
    while True:
        try:
            return link.send({"op": "state"})
        except FatalRemoteError:
            raise
        except RemoteError as err:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise RemoteError(
                    f"the device did not answer within {timeout:.0f} s. Is it a bench build "
                    f"with BENCH_SCENARIO=remote, and awake? A reTerminal Sticky needs "
                    f"--uart-bridge. ({err})"
                ) from err
            if not link.restarted:
                time.sleep(min(0.1, remaining))


def handle(link: Link, request: dict[str, Any]) -> dict[str, Any]:
    """Run one client request against the device and shape the answer."""
    try:
        if request.get("op") == "reset":
            link.reset()
            reply = wait_until_ready(link, READY_TIMEOUT_S)
        else:
            reply = link.send(request)
        frame = reply.pop("frame", None)
        if frame is not None:
            width, height, packed, gray = frame
            out = Path(request["out"])
            out.parent.mkdir(parents=True, exist_ok=True)
            out.write_bytes(encode_png(width, height, packed, gray))
            reply["png"] = str(out)
            reply["crc"] = f"{reply['crc']:08x}"
            if "gcrc" in reply:
                reply["gcrc"] = f"{reply['gcrc']:08x}"
    except (RemoteError, ValueError, OSError) as err:
        return {"ok": 0, "err": "host", "detail": str(err)}
    return reply


def serve(link: Link, listener: socket.socket, keepalive: float | None) -> None:
    """The session loop: one client request at a time, the log drained between them."""
    last_command = time.monotonic()
    while True:
        if b"\n" in link._buffer:
            link.drain()
        ready, _, _ = select.select([listener, link.fd], [], [], 1.0)
        if link.fd in ready:
            link.drain()
        if listener in ready:
            try:
                client, _ = listener.accept()
            except OSError:
                continue
            stop = False
            try:
                with client, client.makefile("rw") as stream:
                    try:
                        request = json.loads(stream.readline())
                    except ValueError:
                        continue
                    if request.get("op") == "stop":
                        stop = True
                        stream.write(json.dumps({"ok": 1, "stopped": True}) + "\n")
                        stream.flush()
                    else:
                        stream.write(json.dumps(handle(link, request)) + "\n")
                        stream.flush()
            except OSError:
                if stop:
                    return
                continue
            if stop:
                return
            last_command = time.monotonic()
        elif keepalive is not None and time.monotonic() - last_command >= keepalive:
            # Push the firmware's idle sleep out while an agent thinks. A
            # device that has gone anyway shows up on the next real command.
            # Preserve `restarted` so the caller still learns about a reboot.
            restarted_before = link.restarted
            with contextlib.suppress(RemoteError):
                reply = link.send({"op": "ping"})
                if reply.get("restarted"):
                    link.restarted = True
            if restarted_before:
                link.restarted = True
            last_command = time.monotonic()


def start(args: argparse.Namespace) -> int:
    session = args.session.resolve()
    session.mkdir(parents=True, exist_ok=True)
    if _request(session, {"op": "state"}, quiet=True) is not None:
        print(f"a session is already running in {session}; stop it first", file=sys.stderr)
        return 1
    if args.reset and not args.uart_bridge:
        print("--reset needs --uart-bridge", file=sys.stderr)
        return 2
    fd: int | None = None
    log = None
    try:
        fd = open_port(args.port, args.uart_bridge)
        log = (session / "serial.log").open("a", encoding="utf-8")
        link = Link(fd, log, args.uart_bridge)
        if args.reset:
            link.reset()
        ready = wait_until_ready(link, args.ready_timeout)
    except (RemoteError, OSError) as err:
        if log is not None:
            log.close()
        if fd is not None:
            with contextlib.suppress(OSError):
                os.close(fd)
        print(err, file=sys.stderr)
        return 1
    # A relative bind keeps the path under the 104-byte limit for a unix
    # socket address however deep the checkout is.
    os.chdir(session)
    Path("ctl.sock").unlink(missing_ok=True)
    listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
    listener.bind("ctl.sock")
    listener.listen(4)
    pid = os.fork()
    if pid:
        ready["session"] = str(session)
        ready["pid"] = pid
        print(json.dumps(ready))
        return 0
    os.setsid()
    signal.signal(signal.SIGHUP, signal.SIG_IGN)
    devnull = os.open(os.devnull, os.O_RDWR)
    for stream in (0, 1, 2):
        os.dup2(devnull, stream)
    try:
        serve(link, listener, None if args.no_keepalive else KEEPALIVE_S)
    except RemoteError as err:
        log.write(f"host: session ended: {err}\n")
    finally:
        Path("ctl.sock").unlink(missing_ok=True)
        log.close()
    return 0


def _request(session: Path, request: dict[str, Any], quiet: bool = False) -> dict[str, Any] | None:
    """Send one request to a running session. None when there is none."""
    here = os.getcwd()
    try:
        os.chdir(session)
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as client:
            client.connect("ctl.sock")
            with client.makefile("rw") as stream:
                stream.write(json.dumps(request) + "\n")
                stream.flush()
                answer = stream.readline()
        return json.loads(answer) if answer else None
    except (OSError, ValueError) as err:
        if not quiet:
            print(
                f"no running session in {session} ({err}); run `remote.py start`", file=sys.stderr
            )
        return None
    finally:
        os.chdir(here)


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument(
        "--session",
        type=Path,
        default=DEFAULT_SESSION,
        help=f"session directory (default {DEFAULT_SESSION})",
    )
    commands = parser.add_subparsers(dest="op", required=True)

    begin = commands.add_parser("start", help="open the port and hold it in the background")
    begin.add_argument("--port", required=True, help="serial device, pty, or eink-qemu socket")
    begin.add_argument("--ready-timeout", type=float, default=READY_TIMEOUT_S)
    begin.add_argument(
        "--uart-bridge",
        action="store_true",
        help="the port is a UART bridge whose DTR and RTS drive GPIO0 and EN "
        "(reTerminal Sticky): keep both down",
    )
    begin.add_argument(
        "--reset",
        action="store_true",
        help="with --uart-bridge, restart the chip first, which wakes a sleeping one",
    )
    begin.add_argument(
        "--no-keepalive",
        action="store_true",
        help="do not ping the device while idle, so its idle sleep can be observed",
    )

    commands.add_parser("stop", help="end the session and release the port")
    commands.add_parser(
        "reset", help="restart the chip through a UART bridge, which wakes a sleeping one"
    )
    commands.add_parser("state", help="report the view, page and cursor")
    commands.add_parser("ping", help="count as activity, pushing the idle sleep out")
    for op, text in (
        ("key", "press one raw key, as a finger would"),
        ("act", "do a logical action, mapped through the saved controls"),
    ):
        sub = commands.add_parser(op, help=text)
        sub.add_argument("name", choices=BUTTONS)
    hold = commands.add_parser("hold", help="hold a raw key for some milliseconds")
    hold.add_argument("name", choices=BUTTONS)
    hold.add_argument("ms", type=int)
    tap = commands.add_parser("tap", help="touch the screen at frame coordinates")
    tap.add_argument("x", type=int)
    tap.add_argument("y", type=int)
    tap.add_argument("ms", type=int, nargs="?", help="contact time (default 60)")
    quiet = commands.add_parser("quiet", help="wait until nothing has painted for a while")
    quiet.add_argument("ms", type=int, nargs="?", help="quiet window (default 1500)")
    frame = commands.add_parser("fb", help="save the frame the panel was last given as a PNG")
    frame.add_argument("-o", "--out", type=Path, required=True)
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    if args.op == "start":
        return start(args)
    request = {key: value for key, value in vars(args).items() if key != "session"}
    if "out" in request:
        request["out"] = str(request["out"].resolve())
    if args.op not in ("stop", "reset"):
        try:
            command_line(1, request)
        except ValueError as err:
            print(err, file=sys.stderr)
            return 2
    reply = _request(args.session, request)
    if reply is None:
        return 1
    print(json.dumps(reply))
    return 0 if reply.get("ok") == 1 else 1


if __name__ == "__main__":
    sys.exit(main())
