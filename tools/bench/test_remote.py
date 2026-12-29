#!/usr/bin/env python3
from __future__ import annotations

import base64
import contextlib
import io
import json
import os
import socket
import struct
import tempfile
import termios
import threading
import unittest
import zlib
from pathlib import Path
from unittest.mock import patch

import remote


class FakeDevice:
    """The firmware end of the wire: reads command lines, writes what a script says."""

    def __init__(self, script) -> None:
        self.host, self.device = socket.socketpair()
        self.received: list[str] = []
        self._script = script
        self._thread = threading.Thread(target=self._run, daemon=True)
        self._thread.start()

    def _run(self) -> None:
        with self.device.makefile("rw", newline="\n") as stream:
            for line in stream:
                self.received.append(line.rstrip("\n"))
                for out in self._script(line.rstrip("\n")):
                    stream.write(out + "\n")
                stream.flush()

    def link(self) -> remote.Link:
        return remote.Link(self.host.fileno())

    def close(self) -> None:
        self.host.close()
        self._thread.join(timeout=2)
        self.device.close()


def seq_of(line: str) -> str:
    return line.split()[0][1:]


STATE = "view=reading page=3 sel=-1 depth=0 busy=0 touch=1 t_ms=1200"


def plane_lines(tag: str, seq: str, rows: list[bytes]) -> list[str]:
    out = []
    for index, row in enumerate(rows):
        if index and row == rows[index - 1]:
            out.append(f"{tag}: {seq} {index} =")
        else:
            out.append(f"{tag}: {seq} {index} {base64.b64encode(row).decode()}")
    return out


def frame_lines(
    seq: str, rows: list[bytes], width: int, gray: list[bytes] | None = None
) -> list[str]:
    out = plane_lines("fb", seq, rows)
    sums = f"crc={zlib.crc32(b''.join(rows)):08x}"
    if gray is not None:
        out += plane_lines("fg", seq, gray)
        sums += f" gcrc={zlib.crc32(b''.join(gray)):08x}"
    out.append(f"remote: seq={seq} ok=1 verb=fb w={width} h={len(rows)} {sums} {STATE}")
    return out


class ReplyParsing(unittest.TestCase):
    def test_reply_fields_are_typed(self) -> None:
        reply = remote.parse_reply(f"remote: seq=7 ok=1 verb=key settled=1 {STATE}\r\n")
        self.assertEqual(
            reply,
            {
                "seq": 7,
                "ok": 1,
                "verb": "key",
                "settled": 1,
                "view": "reading",
                "page": 3,
                "sel": -1,
                "depth": 0,
                "busy": 0,
                "touch": 1,
                "t_ms": 1200,
            },
        )

    def test_ready_line_is_an_event(self) -> None:
        reply = remote.parse_reply("remote: ready proto=1 view=home page=0")
        self.assertEqual(reply["event"], "ready")
        self.assertEqual(reply["proto"], 1)

    def test_refusal_without_a_number(self) -> None:
        reply = remote.parse_reply("remote: seq=? ok=0 err=bad-seq")
        self.assertEqual(reply, {"seq": None, "ok": 0, "err": "bad-seq"})

    def test_checksum_is_read_as_hex(self) -> None:
        # All digits, so a decimal parse would give a different number.
        reply = remote.parse_reply("remote: seq=1 ok=1 verb=fb w=8 h=1 crc=00000010")
        self.assertEqual(reply["crc"], 0x10)

    def test_other_lines_are_not_replies(self) -> None:
        self.assertIsNone(remote.parse_reply("bench: render view=Reading"))
        self.assertIsNone(remote.parse_reply("fb: 1 0 AAAA"))


class CommandLines(unittest.TestCase):
    def test_every_verb(self) -> None:
        cases = [
            ({"op": "state"}, "@4 state\n"),
            ({"op": "ping"}, "@4 ping\n"),
            ({"op": "fb", "out": "x.png"}, "@4 fb\n"),
            ({"op": "key", "name": "page-next"}, "@4 key page-next\n"),
            ({"op": "act", "name": "back"}, "@4 act back\n"),
            ({"op": "hold", "name": "confirm", "ms": 900}, "@4 hold confirm 900\n"),
            ({"op": "tap", "x": 240, "y": 678, "ms": None}, "@4 tap 240 678\n"),
            ({"op": "tap", "x": 240, "y": 678, "ms": 900}, "@4 tap 240 678 900\n"),
            ({"op": "quiet", "ms": None}, "@4 quiet\n"),
            ({"op": "quiet", "ms": 800}, "@4 quiet 800\n"),
        ]
        for request, line in cases:
            with self.subTest(line=line):
                self.assertEqual(remote.command_line(4, request), line)

    def test_longest_line_fits_the_firmware_buffer(self) -> None:
        line = remote.command_line(65_535, {"op": "hold", "name": "page-previous", "ms": 10_000})
        # LINE_MAX in fw-common/src/bench_remote.rs, without the newline.
        self.assertLessEqual(len(line) - 1, 48)

    def test_refused_before_sending(self) -> None:
        bad = [
            {"op": "key", "name": "menu"},
            {"op": "hold", "name": "next", "ms": 0},
            {"op": "hold", "name": "next", "ms": 10_001},
            {"op": "hold", "name": "next", "ms": True},
            {"op": "tap", "x": -1, "y": 0, "ms": None},
            {"op": "tap", "x": True, "y": 1, "ms": None},
            {"op": "tap", "x": 1, "y": False, "ms": None},
            {"op": "tap", "x": 1, "y": 2, "ms": 5_001},
            {"op": "quiet", "ms": 30_001},
            {"op": "quiet", "ms": True},
            {"op": "reboot"},
        ]
        for request in bad:
            with self.subTest(request=request), self.assertRaises(ValueError):
                remote.command_line(1, request)

    def test_budget_covers_the_command_itself(self) -> None:
        short = remote.reply_budget({"op": "key", "name": "next"})
        held = remote.reply_budget({"op": "hold", "name": "next", "ms": 10_000})
        self.assertGreaterEqual(held - short, 10.0)
        tap_500 = remote.reply_budget({"op": "tap", "x": 10, "y": 20, "ms": 500})
        self.assertGreaterEqual(tap_500, (0.5 + 8.0 + 2.0 + 0.04 + 8.0) * remote.CLOCK_SLACK)
        tap_default = remote.reply_budget({"op": "tap", "x": 10, "y": 20, "ms": None})
        self.assertGreaterEqual(tap_default, (0.06 + 8.0 + 2.0 + 0.04 + 8.0) * remote.CLOCK_SLACK)
        self.assertGreater(remote.reply_budget({"op": "fb"}), 90.0)
        self.assertGreater(remote.reply_budget({"op": "quiet", "ms": 30_000}), 90.0)


class Frames(unittest.TestCase):
    def test_rows_and_repeats_rebuild_the_frame(self) -> None:
        rows = [b"\xff\x00", b"\xff\x00", b"\x0f\xf0"]
        frame = remote.FrameCollector(9)
        lines = frame_lines("9", rows, 16)
        for line in lines[:-1]:
            self.assertTrue(frame.feed(line))
        self.assertEqual(frame.finish(remote.parse_reply(lines[-1])), (16, 3, b"".join(rows), None))

    def test_gray_rows_rebuild_the_gray_plane(self) -> None:
        rows, gray = [b"\x7f", b"\xff"], [b"\xff", b"\xbf"]
        frame = remote.FrameCollector(9)
        lines = frame_lines("9", rows, 8, gray)
        for line in lines[:-1]:
            self.assertTrue(frame.feed(line))
        self.assertEqual(
            frame.finish(remote.parse_reply(lines[-1])), (8, 2, b"\x7f\xff", b"\xff\xbf")
        )

    def test_a_damaged_gray_row_fails_its_checksum(self) -> None:
        lines = frame_lines("9", [b"\x7f", b"\xff"], 8, [b"\xff", b"\xbf"])
        frame = remote.FrameCollector(9)
        for line in lines[:3]:
            frame.feed(line)
        frame.feed(f"fg: 9 1 {base64.b64encode(b'\xbe').decode()}")
        with self.assertRaisesRegex(remote.RemoteError, "gray plane checksum"):
            frame.finish(remote.parse_reply(lines[-1]))

    def test_gray_rows_the_reply_does_not_vouch_for_are_an_error(self) -> None:
        lines = frame_lines("9", [b"\x7f"], 8)
        frame = remote.FrameCollector(9)
        frame.feed(lines[0])
        frame.feed("fg: 9 0 /w==")
        with self.assertRaisesRegex(remote.RemoteError, "no checksum"):
            frame.finish(remote.parse_reply(lines[-1]))

    def test_rows_of_another_dump_are_left_alone(self) -> None:
        frame = remote.FrameCollector(9)
        self.assertFalse(frame.feed("fb: 8 0 /wA="))
        self.assertFalse(frame.feed("bench: render view=Home"))

    def test_a_lost_row_is_an_error(self) -> None:
        frame = remote.FrameCollector(9)
        frame.feed("fb: 9 0 /wA=")
        with self.assertRaisesRegex(remote.RemoteError, "row 2 arrived where 1 was due"):
            frame.feed("fb: 9 2 /wA=")

    def test_a_repeat_with_nothing_above_it_is_an_error(self) -> None:
        with self.assertRaises(remote.RemoteError):
            remote.FrameCollector(9).feed("fb: 9 0 =")

    def test_a_damaged_row_fails_the_checksum(self) -> None:
        rows = [b"\xff\x00", b"\x0f\xf0"]
        lines = frame_lines("9", rows, 16)
        frame = remote.FrameCollector(9)
        frame.feed(lines[0])
        frame.feed(f"fb: 9 1 {base64.b64encode(b'\x0f\xf1').decode()}")
        with self.assertRaisesRegex(remote.RemoteError, "checksum"):
            frame.finish(remote.parse_reply(lines[-1]))

    def test_a_short_frame_is_an_error(self) -> None:
        lines = frame_lines("9", [b"\xff", b"\x00"], 8)
        frame = remote.FrameCollector(9)
        frame.feed(lines[0])
        with self.assertRaisesRegex(remote.RemoteError, "1 rows, the reply says 2"):
            frame.finish(remote.parse_reply(lines[-1]))

    def test_invalid_frame_dimensions_are_an_error(self) -> None:
        for width, height in ((0, 2), (8, 0), (-1, 2), (8, -2), (True, 2), (8, False)):
            with self.subTest(width=width, height=height):
                frame = remote.FrameCollector(9)
                with self.assertRaisesRegex(remote.RemoteError, "valid size"):
                    frame.finish({"ok": 1, "w": width, "h": height, "crc": 0})

    def test_png_holds_the_same_pixels(self) -> None:
        # 10 wide, so each row carries padding bits in its second byte.
        packed = b"\xaa\x80\x55\x40\xff\xc0"
        png = remote.encode_png(10, 3, packed)
        self.assertEqual(png[:8], b"\x89PNG\r\n\x1a\n")
        chunks, pos = {}, 8
        while pos < len(png):
            size, kind = struct.unpack(">I4s", png[pos : pos + 8])
            body = png[pos + 8 : pos + 8 + size]
            (crc,) = struct.unpack(">I", png[pos + 8 + size : pos + 12 + size])
            self.assertEqual(crc, zlib.crc32(kind + body))
            chunks[kind] = body
            pos += 12 + size
        self.assertEqual(struct.unpack(">IIBBBBB", chunks[b"IHDR"]), (10, 3, 1, 0, 0, 0, 0))
        raw = zlib.decompress(chunks[b"IDAT"])
        self.assertEqual(raw, b"\x00\xaa\x80\x00\x55\x40\x00\xff\xc0")

    def test_png_with_gray_is_two_bits_deep(self) -> None:
        # Five wide. Row 0: black, gray, white, white, black under gray.
        packed, gray = b"\x77\xff", b"\xb7\xff"
        png = remote.encode_png(5, 2, packed, gray)
        header = png[16:29]
        self.assertEqual(struct.unpack(">IIBBBBB", header), (5, 2, 2, 0, 0, 0, 0))
        size = struct.unpack(">I", png[33:37])[0]
        raw = zlib.decompress(png[41 : 41 + size])
        self.assertEqual(raw, b"\x00\x1f\x3f\x00\xff\xff")

    def test_png_refuses_the_wrong_amount_of_data(self) -> None:
        with self.assertRaises(ValueError):
            remote.encode_png(16, 2, b"\x00\x00\x00")
        with self.assertRaises(ValueError):
            remote.encode_png(8, 2, b"\x00\x00", b"\x00")


class LinkExchange(unittest.TestCase):
    def setUp(self) -> None:
        self.devices: list[FakeDevice] = []

    def tearDown(self) -> None:
        for device in self.devices:
            device.close()

    def device(self, script) -> FakeDevice:
        device = FakeDevice(script)
        self.devices.append(device)
        return device

    def test_reply_is_matched_by_sequence_through_log_noise(self) -> None:
        def script(line: str) -> list[str]:
            return [
                "bench: input button=Some(Next)",
                "remote: seq=999 ok=1 verb=state view=home",
                f"remote: seq={seq_of(line)} ok=1 verb=key settled=1 {STATE}",
            ]

        device = self.device(script)
        reply = device.link().send({"op": "key", "name": "next"})
        self.assertEqual((reply["seq"], reply["verb"], reply["page"]), (1, "key", 3))
        self.assertEqual(device.received, ["@1 key next"])

    def test_sequence_numbers_advance_and_wrap(self) -> None:
        device = self.device(lambda line: [f"remote: seq={seq_of(line)} ok=1 verb=state {STATE}"])
        link = device.link()
        link.send({"op": "state"})
        link.seq = 65_535
        self.assertEqual(link.send({"op": "state"})["seq"], 1)
        self.assertEqual(device.received, ["@1 state", "@1 state"])

    def test_refusal_comes_back_as_a_reply(self) -> None:
        device = self.device(lambda line: [f"remote: seq={seq_of(line)} ok=0 err=unsupported"])
        reply = device.link().send({"op": "tap", "x": 1, "y": 2, "ms": None})
        self.assertEqual((reply["ok"], reply["err"]), (0, "unsupported"))

    def test_unnumbered_refusal_answers_the_command_in_flight(self) -> None:
        device = self.device(lambda _line: ["remote: seq=? ok=0 err=too-long"])
        self.assertEqual(device.link().send({"op": "state"})["err"], "too-long")

    def test_frame_arrives_with_its_reply(self) -> None:
        rows = [b"\xff\x00", b"\xff\x00", b"\x0f\xf0"]
        device = self.device(lambda line: frame_lines(seq_of(line), rows, 16))
        reply = device.link().send({"op": "fb", "out": "unused.png"})
        self.assertEqual(reply["frame"], (16, 3, b"".join(rows), None))

    def test_silence_is_an_error(self) -> None:
        device = self.device(lambda _line: [])
        with (
            patch.object(remote, "REPLY_MARGIN_S", 0.2),
            self.assertRaisesRegex(remote.RemoteError, "no reply to '@1 state'"),
        ):
            device.link().send({"op": "state"})

    def test_a_restart_mid_command_is_an_error(self) -> None:
        device = self.device(lambda _line: ["remote: ready proto=1 view=home"])
        with self.assertRaisesRegex(remote.RemoteError, "restarted"):
            device.link().send({"op": "key", "name": "next"})

    def test_a_buffered_restart_is_handled_before_sending_the_next_command(self) -> None:
        device = self.device(
            lambda line: [f"remote: seq={seq_of(line)} ok=1 verb=key settled=1 {STATE}"]
        )
        link = device.link()
        # Simulate a `remote: ready` read alongside the previous reply and left in _buffer.
        link._buffer = b"remote: ready proto=1 view=home\n"
        reply = link.send({"op": "key", "name": "next"})
        self.assertEqual((reply["ok"], reply.get("restarted")), (1, 1))
        self.assertEqual(device.received, ["@1 key next"])

    def test_wait_until_ready_fails_fast_on_closed_port_and_proto_mismatch(self) -> None:
        closed = self.device(lambda _line: [])
        closed_link = closed.link()
        closed.device.shutdown(socket.SHUT_RDWR)
        with self.assertRaisesRegex(remote.FatalRemoteError, "port closed"):
            remote.wait_until_ready(closed_link, 5.0)

        mismatch = self.device(lambda _line: ["remote: ready proto=2 view=home"])
        with self.assertRaisesRegex(remote.FatalRemoteError, "protocol 2"):
            remote.wait_until_ready(mismatch.link(), 5.0)

    def test_a_restart_between_commands_is_reported_once(self) -> None:
        device = self.device(lambda line: [f"remote: seq={seq_of(line)} ok=1 verb=state {STATE}"])
        link = device.link()
        link.send({"op": "state"})
        device.device.sendall(b"calendula-os: boot\nremote: ready proto=1 view=home\n")
        link.drain(0.3)
        self.assertEqual(link.send({"op": "state"}).get("restarted"), 1)
        self.assertNotIn("restarted", link.send({"op": "state"}))

    def test_another_protocol_version_is_refused(self) -> None:
        device = self.device(lambda _line: ["remote: ready proto=2 view=home"])
        with self.assertRaisesRegex(remote.RemoteError, "protocol 2"):
            device.link().send({"op": "state"})

    def test_a_closed_port_is_an_error(self) -> None:
        device = self.device(lambda _line: [])
        link = device.link()
        device.device.shutdown(socket.SHUT_RDWR)
        with self.assertRaisesRegex(remote.RemoteError, "port closed"):
            link.send({"op": "state"})

    def test_default_drain_reads_available_data_and_notes_restart(self) -> None:
        host, device = socket.socketpair()
        self.addCleanup(host.close)
        self.addCleanup(device.close)
        log = io.StringIO()
        link = remote.Link(host.fileno(), log)
        device.sendall(b"calendula-os: boot\nremote: ready proto=1 view=home\n")
        link.drain()
        self.assertTrue(link.restarted)
        self.assertEqual(
            log.getvalue().splitlines(),
            ["calendula-os: boot", "remote: ready proto=1 view=home"],
        )

    def test_drain_logs_malformed_replies_and_keeps_proto_mismatch_fatal(self) -> None:
        host, device = socket.socketpair()
        self.addCleanup(host.close)
        self.addCleanup(device.close)
        log = io.StringIO()
        link = remote.Link(host.fileno(), log)
        device.sendall(b"remote: seq=1 ok=1 crc=zzzzzzzz\nremote: ready proto=1 view=home\n")
        link.drain()
        self.assertTrue(link.restarted)
        self.assertEqual(
            log.getvalue().splitlines(),
            ["remote: seq=1 ok=1 crc=zzzzzzzz", "remote: ready proto=1 view=home"],
        )
        device.sendall(b"remote: ready proto=2 view=home\n")
        with self.assertRaisesRegex(remote.FatalRemoteError, "protocol 2"):
            link.drain()
        # Calling again with nothing queued returns without blocking.
        link.drain()

    def test_device_log_is_kept(self) -> None:
        device = self.device(
            lambda line: ["bench: render x", f"remote: seq={seq_of(line)} ok=1 verb=state {STATE}"]
        )
        log = io.StringIO()
        link = remote.Link(device.host.fileno(), log)
        link.send({"op": "state"})
        self.assertEqual(log.getvalue().splitlines()[0], "bench: render x")


class Requests(unittest.TestCase):
    def setUp(self) -> None:
        self.device = FakeDevice(self.script)
        self.addCleanup(self.device.close)
        self.rows = [b"\xf0", b"\x0f"]
        self.gray: list[bytes] | None = None

    def script(self, line: str) -> list[str]:
        seq = seq_of(line)
        if " fb" in line:
            return frame_lines(seq, self.rows, 8, self.gray)
        return [f"remote: seq={seq} ok=1 verb=state {STATE}"]

    def test_frame_is_written_as_a_png(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "shots" / "page.png"
            reply = remote.handle(self.device.link(), {"op": "fb", "out": str(out)})
            self.assertEqual(reply["png"], str(out))
            self.assertEqual(reply["crc"], f"{zlib.crc32(b''.join(self.rows)):08x}")
            self.assertNotIn("frame", reply)
            self.assertEqual(out.read_bytes(), remote.encode_png(8, 2, b"".join(self.rows)))
            json.dumps(reply)

    def test_a_gray_frame_is_written_with_its_gray(self) -> None:
        self.gray = [b"\xff", b"\xbf"]
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "page.png"
            reply = remote.handle(self.device.link(), {"op": "fb", "out": str(out)})
            self.assertEqual(reply["gcrc"], f"{zlib.crc32(b''.join(self.gray)):08x}")
            packed, gray = b"".join(self.rows), b"".join(self.gray)
            self.assertEqual(out.read_bytes(), remote.encode_png(8, 2, packed, gray))
            json.dumps(reply)

    def test_a_host_side_failure_is_a_reply_too(self) -> None:
        reply = remote.handle(self.device.link(), {"op": "key", "name": "menu"})
        self.assertEqual((reply["ok"], reply["err"]), (0, "host"))
        self.assertIn("unknown button", reply["detail"])
        self.assertEqual(self.device.received, [])

    def test_png_write_errors_return_host_error_reply(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            existing_dir = Path(tmp) / "dir"
            existing_dir.mkdir()
            dir_reply = remote.handle(self.device.link(), {"op": "fb", "out": str(existing_dir)})
            self.assertEqual((dir_reply["ok"], dir_reply["err"]), (0, "host"))

            parent_file = Path(tmp) / "file"
            parent_file.write_bytes(b"x")
            file_reply = remote.handle(
                self.device.link(), {"op": "fb", "out": str(parent_file / "page.png")}
            )
            self.assertEqual((file_reply["ok"], file_reply["err"]), (0, "host"))


class UartBridge(unittest.TestCase):
    """A port whose DTR and RTS drive GPIO0 and EN, as on the reTerminal Sticky."""

    def test_the_port_opens_with_both_lines_down_at_console_speed(self) -> None:
        primary, secondary = os.openpty()
        self.addCleanup(os.close, primary)
        self.addCleanup(os.close, secondary)
        with patch.object(remote, "_set_modem_lines") as lines:
            fd = remote.open_port(os.ttyname(secondary), uart_bridge=True)
        self.addCleanup(os.close, fd)
        self.assertEqual([call.args[1] for call in lines.call_args_list], [0, 0])
        attrs = termios.tcgetattr(fd)
        self.assertEqual((attrs[4], attrs[5]), (termios.B115200, termios.B115200))
        self.assertFalse(attrs[2] & termios.HUPCL)

    def test_a_usb_console_keeps_its_own_lines(self) -> None:
        primary, secondary = os.openpty()
        self.addCleanup(os.close, primary)
        self.addCleanup(os.close, secondary)
        with patch.object(remote, "_set_modem_lines") as lines:
            self.addCleanup(os.close, remote.open_port(os.ttyname(secondary)))
        lines.assert_not_called()

    def test_open_port_wraps_missing_path_and_termios_errors(self) -> None:
        missing = "/nonexistent/calendula-remote-port"
        with self.assertRaisesRegex(remote.RemoteError, f"cannot open {missing}"):
            remote.open_port(missing)

        primary, secondary = os.openpty()
        self.addCleanup(os.close, primary)
        self.addCleanup(os.close, secondary)
        tty = os.ttyname(secondary)
        with (
            patch.object(remote.termios, "tcgetattr", side_effect=termios.error("bad tty")),
            self.assertRaisesRegex(remote.RemoteError, "bad tty"),
        ):
            remote.open_port(tty)

    def test_start_reports_missing_port_without_traceback(self) -> None:
        missing = "/nonexistent/calendula-remote-port"
        with (
            tempfile.TemporaryDirectory() as tmp,
            contextlib.redirect_stderr(io.StringIO()) as err,
        ):
            code = remote.main(["--session", tmp, "start", "--port", missing])
        self.assertEqual(code, 1)
        self.assertIn(f"cannot open {missing}", err.getvalue())
        self.assertNotIn("Traceback", err.getvalue())

    def test_reset_pulses_en_and_lets_gpio0_go(self) -> None:
        with (
            patch.object(remote, "_set_modem_lines") as lines,
            patch.object(remote.time, "sleep") as sleep,
        ):
            remote.Link(7, uart_bridge=True).reset()
        self.assertEqual(
            [call.args for call in lines.call_args_list], [(7, termios.TIOCM_RTS), (7, 0)]
        )
        sleep.assert_called_once_with(remote.RESET_PULSE_S)

    def test_reset_is_refused_on_a_usb_console(self) -> None:
        with patch.object(remote, "_set_modem_lines") as lines:
            reply = remote.handle(remote.Link(7), {"op": "reset"})
        self.assertEqual((reply["ok"], reply["err"]), (0, "host"))
        self.assertIn("--uart-bridge", reply["detail"])
        lines.assert_not_called()

    def test_reset_answers_once_the_device_is_back(self) -> None:
        def script(line: str) -> list[str]:
            if seq_of(line) == "1":
                return ["remote: ready proto=1 touch=1"]
            return [f"remote: seq={seq_of(line)} ok=1 verb=state {STATE}"]

        device = FakeDevice(script)
        self.addCleanup(device.close)
        link = device.link()
        link.uart_bridge = True
        with patch.object(remote, "_set_modem_lines"), patch.object(remote.time, "sleep"):
            reply = remote.handle(link, {"op": "reset"})
        self.assertEqual((reply["ok"], reply["restarted"]), (1, 1))
        self.assertEqual(device.received, ["@1 state", "@2 state"])

    def test_cli_sends_a_reset_to_the_session(self) -> None:
        with (
            patch.object(remote, "_request", return_value={"ok": 1}) as request,
            contextlib.redirect_stdout(io.StringIO()),
        ):
            self.assertEqual(remote.main(["reset"]), 0)
        self.assertEqual(request.call_args.args[1], {"op": "reset"})

    def test_start_refuses_a_reset_without_a_bridge(self) -> None:
        with (
            tempfile.TemporaryDirectory() as tmp,
            patch.object(remote, "open_port") as open_port,
            contextlib.redirect_stderr(io.StringIO()) as err,
        ):
            code = remote.main(["--session", tmp, "start", "--port", "/dev/null", "--reset"])
        self.assertEqual(code, 2)
        self.assertIn("--uart-bridge", err.getvalue())
        open_port.assert_not_called()


class Session(unittest.TestCase):
    """The serve loop and the client, over real sockets, without the fork."""

    def test_commands_reach_the_device_through_a_session(self) -> None:
        device = FakeDevice(lambda line: [f"remote: seq={seq_of(line)} ok=1 verb=state {STATE}"])
        self.addCleanup(device.close)
        with tempfile.TemporaryDirectory() as tmp:
            session = Path(tmp)
            listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            listener.bind(str(session / "ctl.sock"))
            listener.listen(4)
            server = threading.Thread(
                target=remote.serve, args=(device.link(), listener, None), daemon=True
            )
            server.start()
            here = os.getcwd()
            first = remote._request(session, {"op": "state"})
            second = remote._request(session, {"op": "key", "name": "next"})
            stopped = remote._request(session, {"op": "stop"})
            server.join(timeout=5)
            listener.close()
            self.assertEqual(os.getcwd(), here)
        self.assertEqual((first["seq"], second["seq"]), (1, 2))
        self.assertEqual(stopped, {"ok": 1, "stopped": True})
        self.assertFalse(server.is_alive())
        self.assertEqual(device.received, ["@1 state", "@2 key next"])

    def test_failed_png_write_and_client_disconnect_keep_session_alive(self) -> None:
        rows = [b"\xf0", b"\x0f"]
        entered = threading.Event()
        release = threading.Event()

        def script(line: str) -> list[str]:
            seq = seq_of(line)
            if " fb" in line:
                return frame_lines(seq, rows, 8)
            if " key " in line:
                entered.set()
                release.wait(timeout=2)
            return [f"remote: seq={seq} ok=1 verb=state {STATE}"]

        device = FakeDevice(script)
        self.addCleanup(device.close)
        with tempfile.TemporaryDirectory() as tmp:
            session = Path(tmp)
            listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            listener.bind(str(session / "ctl.sock"))
            listener.listen(4)
            server = threading.Thread(
                target=remote.serve, args=(device.link(), listener, None), daemon=True
            )
            server.start()
            # 1. PNG write failure returns ok=0 err=host without killing serve().
            bad_out = session / "existing_dir"
            bad_out.mkdir()
            bad_reply = remote._request(session, {"op": "fb", "out": str(bad_out)})
            self.assertEqual((bad_reply["ok"], bad_reply["err"]), (0, "host"))
            # 2. Client disconnecting before the reply triggers BrokenPipeError in serve().
            client = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            client.connect(str(session / "ctl.sock"))
            client.sendall((json.dumps({"op": "key", "name": "next"}) + "\n").encode())
            self.assertTrue(entered.wait(timeout=2))
            client.close()
            release.set()
            # 3. Session is still alive and answers the next command.
            after = remote._request(session, {"op": "state"})
            stopped = remote._request(session, {"op": "stop"})
            server.join(timeout=5)
            listener.close()
        self.assertEqual(after["ok"], 1)
        self.assertEqual(stopped, {"ok": 1, "stopped": True})
        self.assertFalse(server.is_alive())

    def test_keepalive_preserves_restart_flag_for_next_command(self) -> None:
        pinged = threading.Event()

        def script(line: str) -> list[str]:
            seq = seq_of(line)
            if " ping" in line:
                pinged.set()
            return [f"remote: seq={seq} ok=1 verb=state {STATE}"]

        device = FakeDevice(script)
        self.addCleanup(device.close)
        link = device.link()
        link.restarted = True
        with tempfile.TemporaryDirectory() as tmp:
            session = Path(tmp)
            listener = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            listener.bind(str(session / "ctl.sock"))
            listener.listen(4)
            server = threading.Thread(target=remote.serve, args=(link, listener, 0.0), daemon=True)
            server.start()
            self.assertTrue(pinged.wait(timeout=3))
            reply = remote._request(session, {"op": "state"})
            stopped = remote._request(session, {"op": "stop"})
            server.join(timeout=5)
            listener.close()
        self.assertEqual((reply["ok"], reply.get("restarted")), (1, 1))
        self.assertEqual(stopped, {"ok": 1, "stopped": True})
        self.assertFalse(server.is_alive())

    def test_no_session_is_reported(self) -> None:
        with tempfile.TemporaryDirectory() as tmp, contextlib.redirect_stderr(io.StringIO()) as err:
            self.assertIsNone(remote._request(Path(tmp), {"op": "state"}))
        self.assertIn("no running session", err.getvalue())

    def test_cli_exit_code_follows_the_device(self) -> None:
        for reply, code in (({"ok": 1, "verb": "state"}, 0), ({"ok": 0, "err": "busy"}, 1)):
            with (
                self.subTest(reply=reply),
                patch.object(remote, "_request", return_value=reply),
                contextlib.redirect_stdout(io.StringIO()) as out,
            ):
                self.assertEqual(remote.main(["state"]), code)
                self.assertEqual(json.loads(out.getvalue()), reply)

    def test_cli_refuses_a_bad_argument_without_a_session(self) -> None:
        with (
            patch.object(remote, "_request") as request,
            contextlib.redirect_stderr(io.StringIO()),
        ):
            self.assertEqual(remote.main(["hold", "next", "20000"]), 2)
            request.assert_not_called()


if __name__ == "__main__":
    unittest.main()
