#!/usr/bin/env python3.14
"""Fail the build when deep sleep would run code from flash after its pads are off.

On the ESP32-S3, esp-hal turns off every digital pad without a hold just before it
asks the chip to sleep. Those pads include GPIO26 to GPIO32, which connect the
flash. From that point the CPU can only run code from RAM, or from a cache line
that it already holds. Anything else hangs with the power latch held, the rails
off and no watchdog.

The loop that does this, `isolate_pads_for_deep_sleep`, is not marked `#[ram]`. It
is in RAM only because the compiler inlines it into `sleep_with_interrupts_disabled`,
which is. It calls `lp_number`, which stays in flash. That call works because the
loop reaches GPIO22 before the flash pads, so the cache already holds the short path
that every later pad takes. Nothing in the source promises either of these, so this
check reads them from the built firmware.

It follows the control flow from the loop to the endless jump that waits for the
chip to go down, and fails when

- the loop is not inside the RAM function, or its end cannot be found,
- a call in between goes to flash, other than to `lp_number`, or cannot be resolved,
- that code reads data from flash, or `lp_number` runs anything for a flash pad or a
  later one that it did not already run for GPIO22.

Usage:
    tools/sleep_entry.py <fw.elf | disassembly.txt>

Set LLVM_OBJDUMP to the GNU objdump of the pinned S3 toolchain, as
`tools/check.sh s3-stack-frames` does. It resolves literal loads and skips the
literal pools, and LLVM's does neither.
"""

from __future__ import annotations

import argparse
import os
import re
import subprocess
import sys
import unittest
from dataclasses import dataclass, field

SLEEP_FUNCTION = "sleep_with_interrupts_disabled"
PAD_FUNCTION = "isolate_pads_for_deep_sleep"
HELPER = "lp_number"

FLASH_CODE = range(0x4200_0000, 0x4400_0000)
FLASH_DATA = range(0x3C00_0000, 0x3E00_0000)
RAM_CODE = range(0x4037_0000, 0x403E_0000)
ROM_CODE = range(0x4000_0000, 0x4006_0000)

# The loop starts at GPIO0 and writes `GPIO_FUNCn_OUT_SEL_CFG` at the first and an
# `IO_MUX_GPIOn` register at the second. Only pads without a low-power number get
# that far, so the compiler may start its pointers at GPIO0 or later.
OUT_SEL_REGS = range(0x6000_4554, 0x6000_4554 + 4 * 49)
IO_MUX_REGS = range(0x6000_9004, 0x6000_9004 + 4 * 49)
# The first pad without a low-power number, and the pads the chip has.
FIRST_DIGITAL_PAD = 22
FIRST_FLASH_PAD = 26
PAD_COUNT = 49
# RTC_CNTL_STATE0, where the sleep request goes.
SLEEP_REQUEST_REG = 0x6000_8018

FUNC_RE = re.compile(r"^(?P<addr>[0-9a-f]+) <(?P<name>.+)>:\s*$")
INSN_RE = re.compile(r"^\s*(?P<addr>[0-9a-f]+):\s+(?:[0-9a-f]{2,8}\s+)+(?P<text>[a-z].*)$")
TARGET_RE = re.compile(r"^(?:0x)?(?P<addr>[0-9a-f]+)$")
# `l32r a8, <address of the literal> <symbol> (<its value> <symbol>)`
LITERAL_RE = re.compile(r"> \((?P<value>[0-9a-f]+)(?: <|\))")
SYM_RE = re.compile(r"^(?P<addr>[0-9a-f]{8}) .{7} \S+\s+(?P<size>[0-9a-f]{8}) (?P<name>.+)$")
REG_RE = re.compile(r"^a(?:1[0-5]|[0-9])$")

NO_FALLTHROUGH = {"j", "jx", "ret", "ret.n", "retw", "retw.n", "ill", "ill.n"}
STORES = {"s8i", "s16i", "s32i", "s32i.n", "s32c1i", "s32e", "s32nb", "ssi", "ssip"}
# Neither writes an address register.
NO_RESULT = STORES | NO_FALLTHROUGH | {"memw", "extw", "isync", "dsync", "esync", "rsync", "nop"}


class CheckFailed(Exception):
    """The image breaks a rule, or cannot be shown to keep it."""


@dataclass(frozen=True)
class Insn:
    addr: int
    mnem: str
    ops: tuple[str, ...]
    # The word that an `l32r` loads.
    literal: int | None = None

    @property
    def is_call(self) -> bool:
        return self.mnem.startswith("call")

    @property
    def target(self) -> int | None:
        """Where a branch, a jump, a loop or a direct call goes."""
        match = TARGET_RE.match(self.ops[-1]) if self.ops else None
        return int(match["addr"], 16) if match else None

    @property
    def is_branch(self) -> bool:
        return self.mnem.startswith(("b", "loop")) and self.mnem != "break"


@dataclass(frozen=True)
class Function:
    name: str
    insns: tuple[Insn, ...]
    index: dict[int, int] = field(hash=False, compare=False)

    @classmethod
    def build(cls, name: str, insns: list[Insn]) -> Function:
        return cls(name, tuple(insns), {insn.addr: i for i, insn in enumerate(insns)})

    def successors(self, i: int) -> list[int]:
        insn = self.insns[i]
        after = [i + 1] if i + 1 < len(self.insns) else []
        if insn.mnem in NO_FALLTHROUGH:
            after = []
        if (insn.is_branch or insn.mnem == "j") and insn.target in self.index:
            after.append(self.index[insn.target])
        # A zero-overhead loop goes back from the instruction before its end.
        for start, other in enumerate(self.insns):
            if other.mnem.startswith("loop") and i + 1 == self.index.get(other.target or 0):
                after.append(start + 1)
        return after


def parse(text: str) -> dict[int, Function]:
    """The functions of a GNU objdump listing, by address."""
    functions: dict[int, Function] = {}
    name, start, insns = "", 0, []

    def finish() -> None:
        if insns:
            functions[start] = Function.build(name, insns)

    for line in text.splitlines():
        if match := FUNC_RE.match(line):
            finish()
            name, start, insns = match["name"], int(match["addr"], 16), []
        elif match := INSN_RE.match(line):
            mnem, _, ops = match["text"].strip().partition("\t")
            # A symbol only follows the last operand, and its name can hold commas.
            operands = ops.split(" <", 1)[0].split(",") if ops else []
            value = LITERAL_RE.search(ops) if mnem == "l32r" else None
            insns.append(
                Insn(
                    int(match["addr"], 16),
                    mnem,
                    tuple(op.strip() for op in operands),
                    int(value["value"], 16) if value else None,
                )
            )
    finish()
    return functions


class Listing:
    """A listing that is already on disk, and the samples of the tests."""

    def __init__(self, text: str):
        self.functions = parse(text)

    def named(self, name: str) -> list[int]:
        return [addr for addr, function in self.functions.items() if name in function.name]

    def name_at(self, addr: int) -> str | None:
        return self.functions[addr].name if addr in self.functions else None

    def function(self, addr: int) -> Function | None:
        return self.functions.get(addr)


class Elf:
    """A firmware ELF, of which only the functions that matter are disassembled."""

    def __init__(self, path: str, objdump: str):
        self.path, self.objdump = path, objdump
        self.symbols: dict[int, tuple[int, str]] = {}
        for line in self.run("-t").splitlines():
            if (match := SYM_RE.match(line)) and int(match["size"], 16):
                self.symbols[int(match["addr"], 16)] = (int(match["size"], 16), match["name"])

    def run(self, *args: str) -> str:
        return subprocess.run(
            [self.objdump, *args, self.path], capture_output=True, text=True, check=True, timeout=60
        ).stdout

    def named(self, name: str) -> list[int]:
        return [addr for addr, (_, symbol) in self.symbols.items() if name in symbol]

    def name_at(self, addr: int) -> str | None:
        return self.symbols[addr][1] if addr in self.symbols else None

    def function(self, addr: int) -> Function | None:
        if addr not in self.symbols:
            return None
        end = addr + self.symbols[addr][0]
        text = self.run("-d", f"--start-address={addr:#x}", f"--stop-address={end:#x}")
        return parse(text).get(addr)


Values = dict[str, int]


def step(insn: Insn, values: Values) -> Values:
    """What the registers and the stack slots hold after `insn`, where that is known."""
    out = dict(values)
    ops = insn.ops
    if insn.is_call:
        # A windowed call leaves the caller its registers below the new window.
        first = int(re.sub(r"\D", "", insn.mnem) or 0)
        for reg in range(first, 16):
            if reg != 1:
                out.pop(f"a{reg}", None)
        return out
    if insn.mnem in STORES:
        # A narrow store or one with a second address leaves the slot unknown.
        if len(ops) == 3 and ops[1] == "a1":
            slot = f"slot {int(ops[2], 0)}"
            if insn.mnem.startswith("s32i") and ops[0] in values:
                out[slot] = values[ops[0]]
            else:
                out.pop(f"slot {int(ops[2], 0) & ~3}", None)
        return out
    if insn.mnem in NO_RESULT or insn.is_branch or not ops:
        return out
    if insn.mnem == "l32r":
        value = insn.literal
    elif insn.mnem in ("mov", "mov.n"):
        value = values.get(ops[1])
    elif insn.mnem in ("l32i", "l32i.n") and ops[1] == "a1":
        value = values.get(f"slot {int(ops[2], 0)}")
    else:
        value = None
    # An instruction outside the base set can write any register it names.
    written = ops[:1] if insn.mnem[:3] != "ee." else ops
    for reg in written:
        out.pop(reg, None)
        if reg == "a1":
            out = {key: known for key, known in out.items() if not key.startswith("slot")}
    if value is not None and REG_RE.match(ops[0]):
        out[ops[0]] = value
    return out


def known_values(function: Function) -> dict[int, Values]:
    """What is known before each instruction, on every path that reaches it."""
    known: dict[int, Values] = {0: {}}
    work = [0]
    while work:
        i = work.pop()
        after = step(function.insns[i], known[i])
        for succ in function.successors(i):
            if succ in known:
                joined = {k: v for k, v in known[succ].items() if after.get(k) == v}
                if joined == known[succ]:
                    continue
                known[succ] = joined
            else:
                known[succ] = after
            work.append(succ)
    return known


Edges = dict[int, list[int]]


def reach(starts: set[int], edges: Edges, without: set[int] | None = None) -> set[int]:
    seen = set(starts) - (without or set())
    work = list(seen)
    while work:
        for succ in edges.get(work.pop(), []):
            if succ not in seen and succ not in (without or set()):
                seen.add(succ)
                work.append(succ)
    return seen


def always_before(start: int, forward: Edges) -> set[int]:
    """The instructions that every way from the entry to `start` goes through."""
    return {i for i in forward if i != start and start not in reach({0}, forward, {i})}


def sleep_region(function: Function) -> set[int]:
    """Every instruction on a way from the pad loop to the final endless jump."""

    def loads(registers: range) -> set[int]:
        # `None in range` compares every number of the range.
        return {
            i
            for i, insn in enumerate(function.insns)
            if insn.literal is not None and insn.literal in registers
        }

    out_sel, io_mux = loads(OUT_SEL_REGS), loads(IO_MUX_REGS)
    if not out_sel or not io_mux:
        raise CheckFailed(
            f"the loop that turns the pads off is not inside {SLEEP_FUNCTION}, so nothing "
            f"keeps {PAD_FUNCTION} in RAM"
        )
    spins = {
        i for i, insn in enumerate(function.insns) if insn.mnem == "j" and insn.target == insn.addr
    }
    forward = {i: function.successors(i) for i in range(len(function.insns))}
    backward: Edges = {}
    for i, succs in forward.items():
        for succ in succs:
            backward.setdefault(succ, []).append(i)
    # After a light sleep the function can go around for another one, and that way
    # leads to the endless jump too. It has to pass what comes before the loop.
    start = min(out_sel | io_mux)
    before = always_before(start, forward)
    region = reach({start}, forward, before) & reach(spins, backward, before)
    if not spins & region:
        raise CheckFailed("no endless jump follows the pad loop, so its end is unknown")
    if not any(function.insns[i].literal == SLEEP_REQUEST_REG for i in region):
        raise CheckFailed("no sleep request follows the pad loop")
    return region


ARITHMETIC = {
    "movi": lambda value: value,
    "mov": lambda value: value,
    "and": lambda left, right: left & right,
    "add": lambda left, right: left + right,
    "addi": lambda left, right: left + right,
    "extui": lambda value, shift, bits: value >> shift & ((1 << bits) - 1),
}


def run_helper(function: Function, gpio: int) -> set[int]:
    """The addresses that `lp_number(gpio)` runs. Anything but arithmetic, branches
    and returns fails, since it could leave the cache."""
    regs = {"a2": gpio}
    ran: set[int] = set()
    i = 0

    def value(op: str) -> int:
        if not REG_RE.match(op):
            return int(op, 0)
        if op not in regs:
            raise CheckFailed(f"{function.name} uses {op} at {insn.addr:#x} before it is known")
        return regs[op]

    while True:
        insn = function.insns[i]
        if insn.addr in ran:
            raise CheckFailed(f"{function.name} loops at {insn.addr:#x}")
        ran.add(insn.addr)
        mnem = insn.mnem.removesuffix(".n")
        taken = mnem == "j"
        if mnem == "retw":
            return ran
        if mnem in ARITHMETIC:
            regs[insn.ops[0]] = ARITHMETIC[mnem](*map(value, insn.ops[1:]))
        elif mnem in ("bltu", "bltui", "bgeu", "bgeui"):
            below = value(insn.ops[0]) < value(insn.ops[1])
            taken = below == mnem.startswith("bltu")
        elif mnem not in ("entry", "j"):
            raise CheckFailed(
                f"{function.name} runs `{insn.mnem}` at {insn.addr:#x} for GPIO{gpio}, "
                "which may leave the cache"
            )
        following = function.index.get(insn.target or 0) if taken else i + 1
        if following is None or following >= len(function.insns):
            raise CheckFailed(f"{function.name} leaves its own code at {insn.addr:#x}")
        i = following


def check_helper(function: Function) -> None:
    """The pads from the first flash pad on may only run what an earlier pad ran."""
    cached = run_helper(function, FIRST_DIGITAL_PAD)
    for gpio in range(FIRST_FLASH_PAD, PAD_COUNT):
        if new := run_helper(function, gpio) - cached:
            raise CheckFailed(
                f"{function.name} runs {min(new):#x} for GPIO{gpio}, which no pad before the "
                "flash pads has put in the cache"
            )


def check_region(image: Listing | Elf, function: Function, region: set[int]) -> list[str]:
    """Check the calls and the flash reads of `region`, and return its callees."""
    known = known_values(function)
    callees: list[str] = []
    for i in sorted(region):
        insn = function.insns[i]
        if insn.literal is not None and insn.literal in FLASH_DATA:
            raise CheckFailed(f"{insn.addr:#x} in {function.name} reads flash at {insn.literal:#x}")
        if insn.mnem == "jx":
            raise CheckFailed(f"{insn.addr:#x} in {function.name} jumps to a computed address")
        if not insn.is_call:
            continue
        values = known.get(i, {})
        target = values.get(insn.ops[0]) if "x" in insn.mnem else insn.target
        if target is None:
            raise CheckFailed(f"the call at {insn.addr:#x} in {function.name} cannot be resolved")
        name = image.name_at(target) or f"{target:#x}"
        if name not in callees:
            callees.append(name)
        if target in ROM_CODE:
            continue
        if target not in RAM_CODE and HELPER not in name:
            raise CheckFailed(
                f"the call at {insn.addr:#x} in {function.name} goes to flash: {name}"
            )
        callee = image.function(target)
        if callee is None:
            raise CheckFailed(f"no code was found for {name}, called at {insn.addr:#x}")
        if HELPER in name:
            check_helper(callee)
        elif callee.name != function.name:
            check_region(image, callee, set(range(len(callee.insns))))
    return callees


def check(image: Listing | Elf) -> str:
    """One line about an image that is fine, or `CheckFailed`."""
    found = image.named(SLEEP_FUNCTION)
    if len(found) != 1:
        raise CheckFailed(f"found {len(found)} functions named {SLEEP_FUNCTION}, expected one")
    function = image.function(found[0])
    if function is None:
        raise CheckFailed(f"no code was found for {SLEEP_FUNCTION}")
    if found[0] not in RAM_CODE:
        raise CheckFailed(f"{SLEEP_FUNCTION} is at {found[0]:#x}, which is not in RAM")
    region = sleep_region(function)
    callees = check_region(image, function, region)
    start = function.insns[min(region)].addr
    return (
        f"  deep sleep turns the pads off from {start:#x} in RAM, {len(region)} instructions, "
        f"calls: {', '.join(callees) or 'none'}"
    )


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("binary", help="firmware ELF, or a pre-dumped GNU objdump listing")
    args = ap.parse_args()
    with open(args.binary, "rb") as handle:
        is_elf = handle.read(4) == b"\x7fELF"
    try:
        if is_elf:
            image = Elf(args.binary, os.environ.get("LLVM_OBJDUMP", "xtensa-esp-elf-objdump"))
        else:
            with open(args.binary) as handle:
                image = Listing(handle.read())
        print(check(image))
    except (OSError, subprocess.SubprocessError) as err:
        print(f"error: could not read {args.binary}: {err}", file=sys.stderr)
        return 2
    except CheckFailed as err:
        print(
            f"error: deep sleep entry: {err}.\n"
            "The flash pads are off by then, so the chip can hang on the way into sleep.\n"
            "See `The Sticky's deep sleep` in docs/ARCHITECTURE.md.",
            file=sys.stderr,
        )
        return 1
    return 0


# Cut down from the release build of 4fbede96 with esp-hal 9a5810bb. The names are
# shortened, and most code before the loop and after the endless jump is left out.
SAMPLE = """
4037abc0 <LowPower::sleep_with_interrupts_disabled>:
4037abc0:	00c136        	entry	a1, 96
4037b163:	f63881        	l32r	a8, 40378a44 <sym_sidata+0x464> (42345b90 <with::<bool, closure#0>>)
4037b166:	0008e0        	callx8	a8
4037b1b9:	6d9897        	bne	a8, a9, 4037b22a <LowPower::sleep_with_interrupts_disabled+0x66a>
4037b1bc:	b60c      	movi.n	a6, 11
4037b1be:	f5d971        	l32r	a7, 40378924 <sym_sidata+0x344> (60009004 <_rtc_slow_bss_end+0x10009004>)
4037b1c1:	f62621        	l32r	a2, 40378a5c <sym_sidata+0x47c> (60004554 <_rtc_slow_bss_end+0x10004554>)
4037b1c4:	f54c81        	l32r	a8, 403786f4 <sym_sidata+0x114> (423474f4 <gpio::wakeup::lp_number>)
4037b1c7:	126182        	s32i	a8, a1, 72
4037b1ca:	f5c652        	addi	a5, a6, -11
4037b1cd:	05ad      	mov.n	a10, a5
4037b1cf:	122182        	l32i	a8, a1, 72
4037b1d2:	0008e0        	callx8	a8
4037b1d5:	180c      	movi.n	a8, 1
4037b1d7:	109a80        	and	a9, a10, a8
4037b1da:	041956        	bnez	a9, 4037b21f <LowPower::sleep_with_interrupts_disabled+0x65f>
4037b204:	112182        	l32i	a8, a1, 68
4037b207:	0289      	s32i.n	a8, a2, 0
4037b21d:	0789      	s32i.n	a8, a7, 0
4037b21f:	224b      	addi.n	a2, a2, 4
4037b221:	774b      	addi.n	a7, a7, 4
4037b223:	661b      	addi.n	a6, a6, 1
4037b225:	c83c      	movi.n	a8, 60
4037b227:	9f9687        	bne	a6, a8, 4037b1ca <LowPower::sleep_with_interrupts_disabled+0x60a>
4037b22a:	b188      	l32i.n	a8, a1, 44
4037b231:	f60d81        	l32r	a8, 40378a68 <sym_sidata+0x488> (60008018 <_rtc_slow_bss_end+0x10008018>)
4037b242:	0899      	s32i.n	a9, a8, 0
4037b246:	f60991        	l32r	a9, 40378a6c <sym_sidata+0x48c> (60008044 <_rtc_slow_bss_end+0x10008044>)
4037b24c:	09a8      	l32i.n	a10, a9, 0
4037b251:	ff1916        	beqz	a9, 4037b246 <LowPower::sleep_with_interrupts_disabled+0x686>
4037b25e:	00a256        	bnez	a2, 4037b26c <LowPower::sleep_with_interrupts_disabled+0x6ac>
4037b269:	ffff06        	j	4037b269 <LowPower::sleep_with_interrupts_disabled+0x6a9>
4037b26c:	1161c2        	s32i	a12, a1, 68
4037b281:	f5be81        	l32r	a8, 4037897c <sym_sidata+0x39c> (42347298 <sleep_impl::rtc_sleep_pu>)
4037b284:	0008e0        	callx8	a8
4037b287:	000a16        	beqz	a10, 4037b163 <LowPower::sleep_with_interrupts_disabled+0x5a3>
4037b2aa:	f01d      	retw.n

423474f4 <gpio::wakeup::lp_number>:
423474f4:	004136        	entry	a1, 32
423474f7:	ffa082        	movi	a8, 255
423474fa:	10a280        	and	a10, a2, a8
423474fd:	083c      	movi.n	a8, 48
423474ff:	1738a7        	bltu	a8, a10, 4234751a <gpio::wakeup::lp_number+0x26>
42347502:	681c      	movi.n	a8, 22
42347504:	07ba87        	bgeu	a10, a8, 4234750f <gpio::wakeup::lp_number+0x1b>
42347507:	aeeb91        	l32r	a9, 42330588 <x+0xf88> (3c1a43c0 <LP_NUMBERS>)
4234750a:	99aa      	add.n	a9, a9, a10
4234750c:	000932        	l8ui	a3, a9, 0
4234750f:	033a87        	bltu	a10, a8, 42347516 <gpio::wakeup::lp_number+0x22>
42347512:	020c      	movi.n	a2, 0
42347514:	f01d      	retw.n
42347516:	120c      	movi.n	a2, 1
42347518:	f01d      	retw.n
4234751a:	abe281        	l32r	a8, 4233297c <x+0x37c> (40379000 <panic_bounds_check>)
4234751d:	0008e0        	callx8	a8

42347298 <sleep_impl::rtc_sleep_pu>:
42347298:	004136        	entry	a1, 32
4234729b:	f01d      	retw.n

4037c000 <ram_helper>:
4037c000:	004136        	entry	a1, 32
4037c003:	f01d      	retw.n
"""


class SleepEntryTests(unittest.TestCase):
    def assert_fails(self, reason: str, *edits: tuple[str, str]) -> None:
        text = SAMPLE
        for old, new in edits:
            self.assertEqual(text.count(old), 1, old)
            text = text.replace(old, new)
        with self.assertRaisesRegex(CheckFailed, reason):
            check(Listing(text))

    def test_the_recorded_build_passes_with_its_one_flash_call(self):
        line = check(Listing(SAMPLE))
        self.assertIn("calls: gpio::wakeup::lp_number", line)
        # Flash calls before the loop and after a light sleep are fine, although the
        # code after a light sleep can go around to the loop again.
        self.assertNotIn("rtc_sleep_pu", line)

    def test_another_flash_call_in_the_loop_fails(self):
        self.assert_fails(
            "goes to flash: sleep_impl::rtc_sleep_pu",
            ("(423474f4 <gpio::wakeup::lp_number>)", "(42347298 <sleep_impl::rtc_sleep_pu>)"),
        )

    def test_a_flash_call_after_the_loop_fails(self):
        self.assert_fails(
            "goes to flash: sleep_impl::rtc_sleep_pu",
            ("l32i.n	a8, a1, 44", "call8	42347298 <sleep_impl::rtc_sleep_pu>"),
        )

    def test_a_pad_loop_that_left_the_function_fails(self):
        call = (
            "l32r	a7, 40378924 <x+0x344> (42346000 <gpio::wakeup::isolate_pads_for_deep_sleep>)"
        )
        self.assert_fails(
            "not inside sleep_with_interrupts_disabled",
            (
                "l32r	a7, 40378924 <sym_sidata+0x344> (60009004 <_rtc_slow_bss_end+0x10009004>)",
                call,
            ),
        )

    def test_a_sleep_function_in_flash_fails(self):
        self.assert_fails(
            "which is not in RAM",
            ("4037abc0 <LowPower::sleep", "4237abc0 <LowPower::sleep"),
        )

    def test_a_missing_or_doubled_sleep_function_fails(self):
        with self.assertRaisesRegex(CheckFailed, "found 0 functions"):
            check(Listing(""))
        double = (
            SAMPLE
            + "\n4037d000 <x::sleep_with_interrupts_disabled>:\n4037d000:	f01d	retw.n\n"
        )
        with self.assertRaisesRegex(CheckFailed, "found 2 functions"):
            check(Listing(double))

    def test_a_call_target_that_changes_on_one_path_is_unresolved(self):
        # The slot no longer holds one value each time around the loop.
        self.assert_fails("cannot be resolved", ("s32i.n	a8, a7, 0", "s32i.n	a8, a1, 72"))
        self.assert_fails("cannot be resolved", ("s32i	a8, a1, 72", "s16i	a8, a1, 74"))

    def test_a_flash_read_in_the_region_fails(self):
        self.assert_fails(
            "reads flash at 0x3c0a0000",
            ("l32i	a8, a1, 68", "l32r	a8, 40378a70 <x+0x1> (3c0a0000 <LP_NUMBERS>)"),
        )

    def test_a_helper_that_leaves_its_cache_line_fails(self):
        self.assert_fails(
            "runs `call8` at 0x42347512 for GPIO22",
            ("movi.n	a2, 0", "call8	42347298 <sleep_impl::rtc_sleep_pu>"),
        )
        # Reads its table for every pad.
        self.assert_fails(
            "runs `l32r` at 0x42347507 for GPIO22",
            ("bgeu	a10, a8, 4234750f", "bltu	a10, a8, 4234750f"),
        )
        # Takes a path for the flash pads that GPIO22 did not take.
        self.assert_fails(
            "runs 0x42347516 for GPIO26",
            ("033a87        	bltu	a10, a8", "033a87        	bgeui	a10, 26"),
        )

    def test_a_ram_callee_is_followed(self):
        in_ram = ("(423474f4 <gpio::wakeup::lp_number>)", "(4037c000 <ram_helper>)")
        self.assertIn("calls: ram_helper", check(Listing(SAMPLE.replace(*in_ram))))
        call = """4037c003:	000000        	call8	42347298 <sleep_impl::rtc_sleep_pu>
4037c006:	f01d      	retw.n"""
        self.assert_fails(
            "in ram_helper goes to flash", in_ram, ("4037c003:	f01d      	retw.n", call)
        )

    def test_a_region_without_an_end_fails(self):
        self.assert_fails("no endless jump", ("j	4037b269 <", "j	4037b26c <"))
        self.assert_fails("no sleep request", ("(60008018 <", "(6000801c <"))


if __name__ == "__main__":
    sys.exit(main())
