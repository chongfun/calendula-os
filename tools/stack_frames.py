#!/usr/bin/env python3.14
"""Fail the build when one function's stack frame gets too big.

The device has no stack guard page. An overflow runs off the bottom of the
stack straight into `.bss`, corrupts whatever static lives there, and surfaces
later as an unrelated panic -- esp-hal's clock singleton unwrapping a `None`,
say, several calls after the function that actually overflowed. Nothing in the
build catches it, and it costs a flash-and-reproduce to find.

The regression this exists to catch was 28 bytes of struct growth. That was
enough to stop LLVM forwarding an `sret` slot into a static, so a 32 KB
decompression window that had always been constructed in place started being
built on the stack first: `ensure_epub_scratch` went from 20,976 to 53,744
bytes against a 42,136-byte stack. The source diff that did it touched none of
the code involved, which is exactly why a human reading the diff will not see
it and a number checked by a machine will.

This is a per-function bound, not a call-depth analysis -- it cannot prove the
whole chain fits. It is a tripwire on the one shape that has actually bitten:
a single frame quietly acquiring a multi-kilobyte temporary.

Usage:
    tools/stack_frames.py <fw.elf | disassembly.txt> [--budget BYTES]

A pre-dumped `objdump -d -t` listing is accepted in place of an ELF so an
already-built binary can be checked without a toolchain. For Xtensa, the
fail-closed unresolved-instruction gate covers Rust-mangled functions, the
unmangled entry point and the trap handlers; unresolved unmangled vendor/SDK
functions are reported separately because their binary/assembly prologues are
not fully modelled. Resolved function frames from both groups are still
checked against the same budget.
"""

from __future__ import annotations

import argparse
import contextlib
import glob
import io
import os
import re
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

# Bytes. The largest legitimate frame today is build_book_cache at ~13,840 --
# while ensure_epub_scratch leaves a ~10,512-byte residual frame from
# miniz_oxide's DecompressorOxide. This budget sits far enough above that to
# leave room for honest drift, and far enough below the 42,136-byte X3 stack
# that a frame reaching it is worth a human deciding whether the call chain
# beneath it still fits.
DEFAULT_BUDGET = 24 * 1024

# Non-Rust assembly entry points and pre-compiled vendor SDK blobs whose stack
# adjustment cannot be bounded as a constant by static analysis:
# - `_abs_start`, `_pre_default_start_trap`, `swint_handler_trampoline`:
#   Low-level boot and exception trap handlers in `esp-riscv-rt` that manipulate
#   `sp` using CSRs or absolute address loads (`auipc`).
# - `ppCalTkipMic`, `ppTxFragmentProc`: Pre-compiled Espressif Wi-Fi SDK blobs
#   in `libpp.a` that use dynamic variable-length stack allocations (VLAs) at
#   runtime.
EXEMPT_UNRESOLVED = {
    "_abs_start",
    "_pre_default_start_trap",
    "ppCalTkipMic",
    "ppTxFragmentProc",
    "swint_handler_trampoline",
}

FUNC_RE = re.compile(r"^[0-9a-f]+\s+<(?P<name>[^.\s<][^<>]*)>:\s*$")
INSN_RE = re.compile(r"^\s*[0-9a-f]+:\s+(?:[0-9a-f]{2,8}\s+)+\s*(?P<mnem>\S+)\s*(?P<ops>.*)$")
IMM_RE = re.compile(r"^-?0x[0-9a-f]+$|^-?\d+$")
# One `llvm-objdump -t` row: address, the seven flag columns, section, a tab,
# then size and name. Only rows whose flags mark a function (`F`) are used.
SYM_RE = re.compile(
    r"^(?P<addr>[0-9a-f]+) (?P<flags>.{7}) \S+\s+(?P<size>[0-9a-f]+) (?:\.hidden )?(?P<name>.+)$"
)


REPO_ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))


class ToolchainUnresolved(Exception):
    """rustup is installed but would not name a toolchain for this repo."""


def pinned_toolchain() -> str | None:
    """Root of the toolchain rustup resolves for this repo, or None without rustup.

    Only an absent `rustup` executable returns None. A rustup that is present
    and fails, say with auto-install disabled and the pinned release not yet
    installed, raises [`ToolchainUnresolved`]: it has not named a toolchain,
    and guessing one from whatever else is installed is the drift the pin
    exists to end.

    `rustup which rustc` run from the repo root honours rust-toolchain.toml and
    a RUSTUP_TOOLCHAIN override alike, so the tools come from the same release
    that compiled the binary. Scanning every installed toolchain and taking the
    last one sorted `stable-...` after `1.99.0-...`, which is exactly the laptop
    that has both and would have read a pinned build with the other release's
    disassembler.
    """
    try:
        rustc = subprocess.run(
            ["rustup", "which", "rustc"],
            cwd=REPO_ROOT,
            capture_output=True,
            text=True,
            check=True,
            timeout=30,
        ).stdout.strip()
    except FileNotFoundError:
        return None
    except (OSError, subprocess.CalledProcessError, subprocess.TimeoutExpired) as err:
        detail = getattr(err, "stderr", None) or str(err)
        raise ToolchainUnresolved(detail.strip()) from err
    if not rustc:
        raise ToolchainUnresolved("rustup which rustc printed nothing")
    return os.path.dirname(os.path.dirname(rustc))


def toolchain_objdump(toolchain: str) -> str:
    """That toolchain's llvm-objdump, or the path it will have once installed.

    Once rustup has named the toolchain, a missing llvm-tools component must
    fail the run with that path in the message, not hand the binary to another
    release's disassembler. The caller's subprocess error is the report.
    """
    hits = sorted(glob.glob(f"{toolchain}/lib/rustlib/*/bin/llvm-objdump"))
    if hits:
        return hits[-1]
    host = "<host>"
    try:
        for line in subprocess.run(
            [os.path.join(toolchain, "bin", "rustc"), "-vV"],
            capture_output=True,
            text=True,
            check=True,
            timeout=30,
        ).stdout.splitlines():
            if line.startswith("host: "):
                host = line.removeprefix("host: ").strip()
    except OSError, subprocess.CalledProcessError, subprocess.TimeoutExpired:
        pass
    return os.path.join(toolchain, "lib", "rustlib", host, "bin", "llvm-objdump")


def find_objdump() -> str:
    if os.environ.get("LLVM_OBJDUMP"):
        return os.environ["LLVM_OBJDUMP"]
    toolchain = pinned_toolchain()
    if toolchain is not None:
        return toolchain_objdump(toolchain)
    # No rustup at all: any installed llvm-objdump is better than none, and the
    # report names which one ran.
    rustup = os.environ.get("RUSTUP_HOME") or os.path.expanduser("~/.rustup")
    hits = sorted(glob.glob(f"{rustup}/toolchains/*/lib/rustlib/*/bin/llvm-objdump"))
    if hits:
        return hits[-1]
    return "llvm-objdump"


def find_nm() -> str:
    if os.environ.get("LLVM_NM"):
        return os.environ["LLVM_NM"]
    return find_objdump().replace("llvm-objdump", "llvm-nm")


def imm(token: str) -> int:
    token = token.strip().rstrip(",")
    if not IMM_RE.match(token):
        raise ValueError(token)
    neg = token.startswith("-")
    body = token[1:] if neg else token
    value = int(body, 16) if body.startswith("0x") else int(body)
    if not neg and body.startswith("0x") and 0x8000_0000 <= value <= 0xFFFF_FFFF:
        value -= 0x1_0000_0000
    return -value if neg else value


def parse_insn_line(line: str) -> tuple[str, list[str]] | None:
    if ":" not in line:
        return None
    colon_idx = line.find(":")
    addr_part = line[:colon_idx].strip()
    if not addr_part.isalnum():
        return None
    rest = line[colon_idx + 1 :]
    if "\t" in rest:
        parts = [p.strip() for p in rest.split("\t") if p.strip()]
        if len(parts) >= 2:
            mnem = parts[1]
            ops_str = parts[2] if len(parts) > 2 else ""
            ops = [p.strip() for p in ops_str.split(",") if p.strip()]
            return mnem, ops
    insn = INSN_RE.match(line)
    if insn:
        ops = [part.strip() for part in insn.group("ops").split(",") if part.strip()]
        return insn.group("mnem"), ops
    return None


def frame_size(instructions: list[tuple[str, list[str]]]) -> int | None:
    """Bytes this function subtracts from `sp`.

    Tracks `sp` through the straight-line instruction stream, following the
    small constant materialisations RISC-V needs for frames over 2 KB: `lui`
    plus `addi` into a scratch register, or `li` plus `slli` when the constant
    has enough trailing zero bits for LLVM to prefer the two compressed
    instructions (0x1700 becomes `li a2, 0x17; slli a2, a2, 0x8`), then
    `sub sp, sp, reg`. Positive adjustments (epilogues) still have their
    operands checked so an untracked write to `sp` fails closed, but they are
    not subtracted from the running total: in a branch-insensitive walk,
    subtracting an early return's epilogue would cancel an allocation that
    remains live on the branch that skipped it. Only counting downward
    adjustments can over-count when two mutually exclusive branches each have
    their own prologue, never under-report.

    Returns `None` if any instruction writes to `sp` in a way that cannot be
    resolved as a constant stack adjustment, or uses an untracked register,
    failing closed rather than silently ignoring the stack modification.
    """
    regs: dict[str, int] = {}
    total = 0
    for mnem, ops in instructions:
        if not ops:
            continue
        if ops[0] == "sp":
            if mnem == "addi" and len(ops) == 3 and ops[1] == "sp":
                try:
                    delta = imm(ops[2])
                except ValueError:
                    # A relocation or symbolic operand on a write to sp. It
                    # cannot be bounded, and skipping it would under-report the
                    # frame -- the one direction this tool must never fail in.
                    return None
            elif mnem == "sub" and len(ops) == 3 and ops[1] == "sp":
                if ops[2] not in regs:
                    return None
                delta = -regs[ops[2]]
            elif mnem == "add" and len(ops) == 3 and ops[1] == "sp":
                if ops[2] not in regs:
                    return None
                delta = regs[ops[2]]
            else:
                # Any unmodeled instruction modifying sp (e.g. mv sp, t0, addi sp, s0, N)
                # cannot be bounded as a frame constant: fail closed.
                return None
            if delta < 0:
                total -= delta
        elif mnem == "lui" and len(ops) == 2:
            # An unresolvable immediate must *invalidate* the destination, not
            # leave the previous constant in place: a later `sub sp, sp, rd`
            # would otherwise consume a stale value and report a confidently
            # wrong frame instead of failing closed.
            try:
                regs[ops[0]] = imm(ops[1]) << 12
            except ValueError:
                regs.pop(ops[0], None)
        elif mnem == "addi" and len(ops) == 3:
            if ops[1] in regs:
                try:
                    regs[ops[0]] = regs[ops[1]] + imm(ops[2])
                except ValueError:
                    regs.pop(ops[0], None)
            else:
                regs.pop(ops[0], None)
        elif mnem == "li" and len(ops) == 2:
            try:
                regs[ops[0]] = imm(ops[1])
            except ValueError:
                regs.pop(ops[0], None)
        elif mnem == "slli" and len(ops) == 3:
            if ops[1] in regs:
                try:
                    regs[ops[0]] = regs[ops[1]] << imm(ops[2])
                except ValueError:
                    regs.pop(ops[0], None)
            else:
                regs.pop(ops[0], None)
        elif mnem == "mv" and len(ops) == 2:
            if ops[1] in regs:
                regs[ops[0]] = regs[ops[1]]
            else:
                regs.pop(ops[0], None)
        else:
            # Any unmodeled instruction that writes to a register invalidates
            # any previously tracked constant for that register so a subsequent
            # sp adjustment cannot consume a stale value.
            regs.pop(ops[0], None)
    return total


# Summarise unsupported stack adjustments rather than dumping thousands of
# function names without explaining which Xtensa instructions need modelling.
XTENSA_UNRESOLVED: dict[str, tuple[int, str]] = {}


def xtensa_unresolved(op: str, ops: list[str], reason: str) -> None:
    key = f"{reason}: {op}"
    count, example = XTENSA_UNRESOLVED.get(key, (0, ""))
    XTENSA_UNRESOLVED[key] = (count + 1, example or ", ".join(ops))


def _xtensa_call_clobbers(op: str) -> tuple[str, ...] | None:
    """Return registers clobbered across an Xtensa call instruction, or None for full clear."""
    if op in ("call4", "callx4"):
        return tuple(f"a{i}" for i in range(4, 16))
    if op in ("call8", "callx8"):
        return tuple(f"a{i}" for i in range(8, 16))
    if op in ("call12", "callx12"):
        return tuple(f"a{i}" for i in range(12, 16))
    return None


def _xtensa_branch_target(op: str, ops: list[str]) -> int | None:
    """Extract numeric branch/jump target address from objdump operands, if present."""
    if not ops or not (op.startswith("b") or op in ("j", "loop", "loopnez", "loopgtz")):
        return None
    target_tok = ops[-1].split()[0]
    try:
        return int(target_tok, 16)
    except ValueError:
        return None


def xtensa_frame_size(
    instructions: list[tuple[str, list[str]]],
    *,
    addrs: list[int] | None = None,
) -> int | None:
    """Bound Xtensa's per-function stack allocation (a1 is the stack pointer).

    Windowed ABI `entry a1, N` allocates N bytes. Explicit addi/addmi and
    register-based adjustments also count. As on RISC-V, only downward
    adjustments count: branches can skip epilogues. Register constants are
    invalidated across calls and across control-flow joins (branch/jump
    targets) so path-dependent constants cannot hide an over-budget frame.
    """
    branch_targets: set[int] = set()
    if addrs is not None:
        for mnemonic, ops in instructions:
            target = _xtensa_branch_target(mnemonic.lower(), ops)
            if target is not None:
                branch_targets.add(target)

    regs: dict[str, int] = {}
    total = 0
    for idx, (mnemonic, ops) in enumerate(instructions):
        if addrs is not None and addrs[idx] in branch_targets:
            regs.clear()
        if not ops:
            if mnemonic.lower() in ("ret", "ret.n", "retw", "retw.n"):
                regs.clear()
            continue
        op = mnemonic.lower()
        dst = ops[0]
        # Xtensa GNU as emits this identity OR as a no-op. Since all operands
        # are the same stack pointer, it cannot change the stack depth.
        if op == "or" and len(ops) == 3 and ops == ["a1", "a1", "a1"]:
            continue
        if op == "entry" and len(ops) == 2 and dst in ("a1", "sp"):
            try:
                allocated = imm(ops[1])
            except ValueError:
                return xtensa_unresolved(op, ops, "unparseable entry")
            if allocated < 0:
                return xtensa_unresolved(op, ops, "negative entry")
            total += allocated
            continue

        # Stores do not modify registers or control flow.
        if op in ("s32i", "s32i.n", "s32e", "s16i", "s8i"):
            continue
        # Calls can return values and clobber caller-window registers.
        if op.startswith("call"):
            clobbered = _xtensa_call_clobbers(op)
            if clobbered is None:
                regs.clear()
            else:
                for reg in clobbered:
                    regs.pop(reg, None)
            continue
        # Unconditional jumps end straight-line flow; conditional branches
        # require target-join invalidation (or full clear without addresses).
        if op in ("j", "jx"):
            regs.clear()
            continue
        if op.startswith("b") or op in ("loop", "loopnez", "loopgtz"):
            if addrs is None:
                regs.clear()
            continue

        if dst in ("a1", "sp"):
            if op in ("addi", "addi.n", "addmi") and len(ops) == 3 and ops[1] in ("a1", "sp"):
                try:
                    delta = imm(ops[2])
                except ValueError:
                    return xtensa_unresolved(op, ops, "unparseable adjustment")
            elif op in ("add", "add.n", "sub") and len(ops) == 3 and ops[1] in ("a1", "sp"):
                value = regs.get(ops[2])
                if value is None:
                    return xtensa_unresolved(op, ops, "untracked register")
                delta = -value if op == "sub" else value
            else:
                return xtensa_unresolved(op, ops, "unsupported stack write")
            if delta < 0:
                total -= delta
        elif op in ("movi", "movi.n") and len(ops) == 2:
            try:
                regs[dst] = imm(ops[1])
            except ValueError:
                regs.pop(dst, None)
        elif op in ("addi", "addi.n", "addmi") and len(ops) == 3:
            if ops[1] in regs:
                try:
                    regs[dst] = regs[ops[1]] + imm(ops[2])
                except ValueError:
                    regs.pop(dst, None)
            else:
                regs.pop(dst, None)
        elif op in ("mov", "mov.n") and len(ops) == 2:
            if ops[1] in regs:
                regs[dst] = regs[ops[1]]
            else:
                regs.pop(dst, None)
        elif op == "slli" and len(ops) == 3:
            if ops[1] in regs:
                try:
                    regs[dst] = regs[ops[1]] << imm(ops[2])
                except ValueError:
                    regs.pop(dst, None)
            else:
                regs.pop(dst, None)
        else:
            # Never reuse a stale constant after an unmodelled register write.
            regs.pop(dst, None)
    return total


def symbol_extents(disassembly: str) -> dict[tuple[int, str], int]:
    """Size of each sized function symbol, keyed by its address and name.

    Read from the `SYMBOL TABLE:` that `llvm-objdump -t` prints ahead of the
    disassembly. A listing dumped without `-t` has none, and every function
    then runs to the next header as before.
    """
    extents: dict[tuple[int, str], int] = {}
    for line in disassembly.splitlines():
        sym = SYM_RE.match(line)
        if sym and "F" in sym.group("flags") and int(sym.group("size"), 16):
            extents[(int(sym.group("addr"), 16), sym.group("name"))] = int(sym.group("size"), 16)
    return extents


def parse(disassembly: str, *, arch: str = "riscv") -> dict[str, int | None]:
    """Frame size of every function in an `llvm-objdump -d` listing.

    `llvm-objdump` labels code only where a symbol starts, so code past a
    symbol's end runs on under its header until the next symbol: vendor blobs
    such as libphy keep static routines with no symbol of their own there.
    Since `frame_size` sums every allocation, folding those routines in would
    add their independent frames to the named function. Where the symbol table
    gives a size, each function stops at its own end, and the code after it is
    checked as a separate `name+0xoffset` entry so an oversized or untracked
    frame there still fails. That entry can still sum several anonymous
    routines, an over-count in the safe direction.
    """
    if arch not in ("riscv", "xtensa"):
        raise ValueError(f"unsupported architecture: {arch}")
    extents = symbol_extents(disassembly)
    frames: dict[str, int | None] = {}
    name: str | None = None
    start = 0
    end: int | None = None
    body: list[tuple[str, list[str]]] = []
    body_addrs: list[int] = []

    def finish_fn(fn_name: str, insns: list[tuple[str, list[str]]], insn_addrs: list[int]) -> None:
        size = xtensa_frame_size(insns, addrs=insn_addrs) if arch == "xtensa" else frame_size(insns)
        if fn_name in frames:
            prev = frames[fn_name]
            frames[fn_name] = None if prev is None or size is None else max(prev, size)
        else:
            frames[fn_name] = size

    for line in disassembly.splitlines():
        header = FUNC_RE.match(line)
        if header:
            header_name = header.group("name")
            header_addr = int(line.split()[0], 16)
            header_size = extents.get((header_addr, header_name))
            # GNU objdump can print internal non-function labels inside a sized
            # Xtensa function; keep scanning the enclosing function until its
            # extent ends rather than truncating before later stack allocations.
            if (
                arch == "xtensa"
                and name is not None
                and end is not None
                and header_size is None
                and start <= header_addr < end
            ):
                continue
            if name is not None:
                finish_fn(name, body, body_addrs)
            name, body, body_addrs = header_name, [], []
            start = header_addr
            size = header_size
            end = start + size if size is not None else None
            if arch == "xtensa" and size is None:
                # Xtensa flash interleaves literal pools with instructions.
                # Untyped symbols and gaps are *not* executable functions;
                # linearly decoding their bytes produces spurious `a1` writes.
                # Only ELF function symbols with a known size can be bounded.
                name = None
            continue
        insn = parse_insn_line(line)
        if insn and name is not None:
            addr = int(line[: line.index(":")].strip(), 16)
            if end is not None and addr >= end:
                finish_fn(name, body, body_addrs)
                if arch == "xtensa":
                    # Never decode post-function literal pools as instructions.
                    name = None
                    continue
                name, body, body_addrs, end = f"{name}+{addr - start:#x}", [], [], None
            body.append(insn)
            body_addrs.append(addr)
    if name is not None:
        finish_fn(name, body, body_addrs)
    return frames


# The entry point and trap handlers that xtensa-lx-rt, esp-hal and esp-rtos export
# without mangling. They fail closed like Rust-mangled (`_R*`, `_ZN*`) functions.
# `main` checks that the ELF still has each one, so a rename upstream fails the
# gate until this list follows it.
XTENSA_FAIL_CLOSED_UNMANGLED: frozenset[str] = frozenset(
    {
        "EspDefaultHandler",
        "__default_double_exception",
        "__default_exception",
        "__default_interrupt",
        "__default_user_exception",
        "__level_1_interrupt",
        "__level_2_interrupt",
        "__level_3_interrupt",
        "__level_4_interrupt",
        "__level_5_interrupt",
        "__level_6_interrupt",
        "__level_7_interrupt",
        "__user_exception",
        "main",
    }
)


def classify_unresolved(frames: dict[str, int | None], arch: str) -> tuple[list[str], list[str]]:
    """Return (blocking, warned) unknown frames.

    RISC-V retains its historical per-symbol vendor exemptions. Xtensa
    precompiled Wi-Fi/PHY libraries include symbols whose assembly cannot be
    safely decoded with the Rust frame model. Check all resolved functions,
    fail closed for Rust-mangled and known Rust/runtime unmangled symbols, and
    report unresolved vendor/SDK symbols without silently treating them as
    zero-byte frames.
    """
    unknown = [
        name for name, size in frames.items() if size is None and name not in EXEMPT_UNRESOLVED
    ]
    if arch == "xtensa":

        def is_rust_or_runtime(name: str) -> bool:
            return name.startswith(("_R", "_ZN")) or name in XTENSA_FAIL_CLOSED_UNMANGLED

        return (
            [name for name in unknown if is_rust_or_runtime(name)],
            [name for name in unknown if not is_rust_or_runtime(name)],
        )
    return unknown, []


def stack_region(elf: str) -> int | None:
    """`_stack_start - _stack_end`, for context in the report."""
    try:
        nm = find_nm()
    except ToolchainUnresolved:
        return None
    try:
        out = subprocess.run(
            [nm, elf], capture_output=True, text=True, check=True, timeout=30
        ).stdout
    except subprocess.CalledProcessError, FileNotFoundError, subprocess.TimeoutExpired:
        return None
    marks = {}
    for line in out.splitlines():
        parts = line.split()
        if len(parts) == 3 and parts[2] in ("_stack_start", "_stack_end"):
            marks[parts[2]] = int(parts[0], 16)
    if len(marks) == 2:
        return marks["_stack_start"] - marks["_stack_end"]
    return None


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("binary", help="firmware ELF, or a pre-dumped llvm-objdump listing")
    ap.add_argument("--arch", choices=("riscv", "xtensa"), default="riscv")
    ap.add_argument(
        "--budget", type=int, default=int(os.environ.get("STACK_FRAME_BUDGET", DEFAULT_BUDGET))
    )
    ap.add_argument("--top", type=int, default=5)
    args = ap.parse_args()

    with open(args.binary, "rb") as handle:
        is_elf = handle.read(4) == b"\x7fELF"

    if is_elf:
        try:
            objdump = find_objdump()
        except ToolchainUnresolved as err:
            print(
                f"error: rustup would not name a toolchain for this repo: {err}\n"
                "Install the pinned release with:\n"
                "  rustup toolchain install\n"
                "or point LLVM_OBJDUMP at the matching one.",
                file=sys.stderr,
            )
            return 2
        try:
            disassembly = subprocess.run(
                [objdump, "-d", "-t", args.binary],
                capture_output=True,
                text=True,
                check=True,
                timeout=30,
            ).stdout
        except (subprocess.CalledProcessError, FileNotFoundError, subprocess.TimeoutExpired) as err:
            print(
                f"error: failed to run {objdump}: {err}\n"
                "Install it with:\n"
                "  rustup component add llvm-tools\n"
                "or point LLVM_OBJDUMP at one.",
                file=sys.stderr,
            )
            return 2
        region = stack_region(args.binary)
    else:
        with open(args.binary) as handle:
            disassembly = handle.read()
        region = None

    frames = parse(disassembly, arch=args.arch)
    if not frames:
        print(f"error: no functions found in {args.binary}", file=sys.stderr)
        return 2
    if args.arch == "xtensa":
        rust_functions = sum(name.startswith("_R") for name in frames)
        if rust_functions < 100:
            print(
                f"error: only {rust_functions} Rust-mangled Xtensa function symbols analysed; "
                "expected a full firmware ELF with a symbol table",
                file=sys.stderr,
            )
            return 2
        missing = sorted(XTENSA_FAIL_CLOSED_UNMANGLED - frames.keys())
        if missing:
            print(
                f"error: not in the ELF as sized functions: {', '.join(missing)}\n"
                "Update XTENSA_FAIL_CLOSED_UNMANGLED to the names the runtime uses now.",
                file=sys.stderr,
            )
            return 2

    unresolved, warned = classify_unresolved(frames, args.arch)
    if warned:
        print(
            f"warning: {len(warned)} unmangled Xtensa functions have unresolvable stack "
            "adjustments (e.g. precompiled SDK); these are not fail-closed. "
            "The gate remains strict for Rust-mangled functions, the entry point "
            "and trap handlers.",
            file=sys.stderr,
        )
        for name in warned[:5]:
            print(f"  excluded unresolved: {name}", file=sys.stderr)
    if unresolved and args.arch == "xtensa":
        print("Unsupported Xtensa stack adjustments (count and example):", file=sys.stderr)
        for reason, (count, example) in sorted(
            XTENSA_UNRESOLVED.items(), key=lambda item: item[1][0], reverse=True
        )[:12]:
            print(f"  {count} x {reason} (e.g. {example})", file=sys.stderr)
    if unresolved:
        print(
            f"\nerror: could not resolve stack adjustment for {len(unresolved)} function(s):\n"
            + "\n".join(f"  {name}" for name in unresolved[:10])
            + ("\n  ..." if len(unresolved) > 10 else "")
            + "\nAn instruction modified sp with an untracked register or unmodeled operation.\n"
            "Fail closed to prevent uncaught stack overflows on device.",
            file=sys.stderr,
        )
        return 1

    exempt = [name for name, size in frames.items() if size is None and name in EXEMPT_UNRESOLVED]
    valid_frames: dict[str, int] = {k: v for k, v in frames.items() if v is not None}
    ranked = sorted(valid_frames.items(), key=lambda kv: kv[1], reverse=True)
    label = f"stack region {region} B, " if region is not None else ""
    exempt_label = f" ({len(exempt)} exempt unresolved)" if exempt else ""
    print(f"  {label}budget {args.budget} B, {len(valid_frames)} functions{exempt_label}")
    for name, size in ranked[: args.top]:
        print(f"  {size:>8} B  {name}")

    worst_name, worst = ranked[0]
    if worst > args.budget:
        sys.stdout.flush()  # so the report above precedes the error in CI logs
        print(
            f"\nerror: {worst_name} allocates {worst} B, over the {args.budget} B budget.\n"
            "A frame this size overflows into .bss on the device, which surfaces as an\n"
            "unrelated panic far from the cause. Shrink it -- most often by holding a\n"
            "large value behind a reference to a static rather than by value -- or raise\n"
            "DEFAULT_BUDGET in this file with a note saying why the call chain still fits.",
            file=sys.stderr,
        )
        return 1
    return 0


class TestToolResolution(unittest.TestCase):
    def test_pinned_toolchain_with_llvm_tools(self) -> None:
        with tempfile.TemporaryDirectory() as tc:
            tool = os.path.join(tc, "lib", "rustlib", "x-y-z", "bin", "llvm-objdump")
            os.makedirs(os.path.dirname(tool))
            open(tool, "w").close()
            with (
                mock.patch.dict(os.environ, {}, clear=True),
                mock.patch(__name__ + ".pinned_toolchain", return_value=tc),
            ):
                self.assertEqual(find_objdump(), tool)

    # The resolved toolchain lacking llvm-tools must surface as that toolchain's
    # missing path, never as a quiet switch to whichever other toolchain has one.
    def test_pinned_toolchain_without_llvm_tools_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tc, tempfile.TemporaryDirectory() as home:
            other = os.path.join(home, "toolchains", "stable-x", "lib", "rustlib", "x", "bin")
            os.makedirs(other)
            open(os.path.join(other, "llvm-objdump"), "w").close()
            with (
                mock.patch.dict(os.environ, {"RUSTUP_HOME": home}, clear=True),
                mock.patch(__name__ + ".pinned_toolchain", return_value=tc),
            ):
                chosen = find_objdump()
            self.assertTrue(chosen.startswith(tc), chosen)
            self.assertFalse(os.path.exists(chosen))

    # A rustup that is present and fails has not named a toolchain, so no
    # other toolchain's tools may stand in for the one it would have named.
    def test_present_but_failing_rustup_fails_closed(self) -> None:
        failure = subprocess.CalledProcessError(1, ["rustup"], stderr="no toolchain installed")
        with (
            mock.patch.dict(os.environ, {}, clear=True),
            mock.patch(__name__ + ".subprocess.run", side_effect=failure),
            self.assertRaises(ToolchainUnresolved) as raised,
        ):
            find_objdump()
        self.assertIn("no toolchain installed", str(raised.exception))

    def test_absent_rustup_is_the_only_way_to_the_scan(self) -> None:
        with tempfile.TemporaryDirectory() as home:
            tool = os.path.join(home, "toolchains", "stable-x", "lib", "rustlib", "x", "bin")
            os.makedirs(tool)
            open(os.path.join(tool, "llvm-objdump"), "w").close()
            with (
                mock.patch.dict(os.environ, {"RUSTUP_HOME": home}, clear=True),
                mock.patch(__name__ + ".subprocess.run", side_effect=FileNotFoundError("rustup")),
            ):
                self.assertEqual(find_objdump(), os.path.join(tool, "llvm-objdump"))

    def test_without_rustup_scans_installed_toolchains(self) -> None:
        with tempfile.TemporaryDirectory() as home:
            tool = os.path.join(home, "toolchains", "stable-x", "lib", "rustlib", "x", "bin")
            os.makedirs(tool)
            open(os.path.join(tool, "llvm-objdump"), "w").close()
            with (
                mock.patch.dict(os.environ, {"RUSTUP_HOME": home}, clear=True),
                mock.patch(__name__ + ".pinned_toolchain", return_value=None),
            ):
                self.assertEqual(find_objdump(), os.path.join(tool, "llvm-objdump"))

    def test_env_override_wins(self) -> None:
        with mock.patch.dict(os.environ, {"LLVM_OBJDUMP": "/x/objdump"}, clear=True):
            self.assertEqual(find_objdump(), "/x/objdump")


class TestStackFrames(unittest.TestCase):
    def test_direct_small_frame(self) -> None:
        insns = [("addi", ["sp", "sp", "-32"])]
        self.assertEqual(frame_size(insns), 32)

    def test_large_frame_lui_addi_sub(self) -> None:
        insns = [
            ("lui", ["t0", "5"]),
            ("addi", ["t0", "t0", "1024"]),
            ("sub", ["sp", "sp", "t0"]),
        ]
        self.assertEqual(frame_size(insns), 21504)

    # rustc 1.99.0 materialised the display task's 0x1700-byte allocation this
    # way instead of `lui`/`addi`: two compressed instructions where the
    # constant's low eight bits are zero. The frame was 6,144 bytes on the
    # device and the check failed closed on a tooling gap, not a real overflow.
    def test_large_frame_li_slli_sub(self) -> None:
        # Copied verbatim from the X4 release build of PR #115's display task.
        lines = [
            "4225d970: 7111         \taddi\tsp, sp, -0x100",
            "4225d98c: 465d         \tli\ta2, 0x17",
            "4225d98e: 0622         \tslli\ta2, a2, 0x8",
            "4225d990: 40c10133     \tsub\tsp, sp, a2",
            "4226211e: 455d         \tli\ta0, 0x17",
            "42262120: 0422         \tslli\ta0, a0, 0x8",
            "42262122: 00a10133     \tadd\tsp, sp, a0",
            "4226213e: 6111         \taddi\tsp, sp, 0x100",
        ]
        insns = [parse_insn_line(line) for line in lines]
        self.assertNotIn(None, insns)
        self.assertEqual(frame_size(insns), 0x100 + 0x1700)

    def test_slli_of_untracked_register_fails_closed(self) -> None:
        insns = [
            ("slli", ["a2", "a3", "0x8"]),
            ("sub", ["sp", "sp", "a2"]),
        ]
        self.assertIsNone(frame_size(insns))

    def test_epilogue_does_not_increase_peak(self) -> None:
        insns = [
            ("addi", ["sp", "sp", "-64"]),
            ("addi", ["sp", "sp", "64"]),
        ]
        self.assertEqual(frame_size(insns), 64)

    def test_untracked_register_fails_closed(self) -> None:
        insns = [("sub", ["sp", "sp", "a5"])]
        self.assertIsNone(frame_size(insns))

    def test_unknown_sp_write_fails_closed(self) -> None:
        insns = [("mv", ["sp", "t0"])]
        self.assertIsNone(frame_size(insns))

    def test_untracked_overwritten_register_fails_closed(self) -> None:
        insns = [
            ("lui", ["t0", "5"]),
            ("lw", ["t0", "0(a0)"]),
            ("sub", ["sp", "sp", "t0"]),
        ]
        self.assertIsNone(frame_size(insns))

    def test_unknown_add_sp_fails_closed(self) -> None:
        insns = [("add", ["sp", "sp", "a5"])]
        self.assertIsNone(frame_size(insns))

    def test_tracked_add_sp_restores_frame(self) -> None:
        insns = [
            ("lui", ["t0", "5"]),
            ("addi", ["t0", "t0", "1024"]),
            ("sub", ["sp", "sp", "t0"]),
            ("add", ["sp", "sp", "t0"]),
        ]
        self.assertEqual(frame_size(insns), 21504)

    def test_an_epilogue_laid_out_before_the_prologue_still_counts(self) -> None:
        # The shape `wpa_sm_step` has in the firmware ELF: GCC's shrink-wrapping
        # puts an early return's epilogue ahead of the prologue in code order.
        insns = [
            ("beqz", ["a0", "0x10"]),
            ("addi", ["sp", "sp", "0x20"]),
            ("ret", []),
            ("addi", ["sp", "sp", "-0x20"]),
            ("sw", ["ra", "28(sp)"]),
        ]
        self.assertEqual(frame_size(insns), 32)

    def test_a_large_epilogue_before_the_prologue_still_counts(self) -> None:
        insns = [
            ("lui", ["t0", "5"]),
            ("add", ["sp", "sp", "t0"]),
            ("ret", []),
            ("sub", ["sp", "sp", "t0"]),
        ]
        self.assertEqual(frame_size(insns), 5 << 12)

    def test_skipped_epilogue_does_not_cancel_earlier_allocation(self) -> None:
        # The branch jumps over the early-return epilogue to the second
        # allocation, so both allocations are live together on that path.
        insns = [
            ("addi", ["sp", "sp", "-1024"]),
            ("beqz", ["a0", "0x10"]),
            ("addi", ["sp", "sp", "1024"]),
            ("ret", []),
            ("lui", ["t0", "6"]),
            ("sub", ["sp", "sp", "t0"]),
        ]
        self.assertEqual(frame_size(insns), 1024 + (6 << 12))

    def test_skipped_register_epilogue_does_not_cancel_earlier_allocation(self) -> None:
        insns = [
            ("lui", ["t0", "1"]),
            ("sub", ["sp", "sp", "t0"]),
            ("beqz", ["a0", "0x10"]),
            ("add", ["sp", "sp", "t0"]),
            ("ret", []),
            ("lui", ["t1", "6"]),
            ("sub", ["sp", "sp", "t1"]),
        ]
        self.assertEqual(frame_size(insns), (1 << 12) + (6 << 12))

    # The tab-separated form is what llvm-objdump actually emits, so it is the
    # branch that runs against every real binary -- while the space-separated
    # cases below only reach the INSN_RE fallback. These three lines are copied
    # verbatim out of an `llvm-objdump -d` of the X3 release build.
    def test_parse_real_objdump_line(self) -> None:
        line = "40380190: 94410113     \taddi\tsp, sp, -0x6bc"
        self.assertEqual(parse_insn_line(line), ("addi", ["sp", "sp", "-0x6bc"]))

    def test_parse_real_objdump_register_operand(self) -> None:
        line = "42316464: 40b10133     \tsub\tsp, sp, a1"
        self.assertEqual(parse_insn_line(line), ("sub", ["sp", "sp", "a1"]))

    def test_parse_real_compressed_line_without_operands(self) -> None:
        # RVC, two bytes, no operand field at all.
        self.assertEqual(parse_insn_line("40380698: 8082         \tret"), ("ret", []))

    def test_parse_real_objdump_frame_round_trip(self) -> None:
        # The two forms must agree end to end, since the whole tool rests on it.
        lines = [
            "4231644a: 7111         \taddi\tsp, sp, -0x100",
            "4231645e: 6595         \tlui\ta1, 0x5",
            "42316460: 0e058593     \taddi\ta1, a1, 0xe0",
            "42316464: 40b10133     \tsub\tsp, sp, a1",
        ]
        insns = [parse_insn_line(line) for line in lines]
        self.assertNotIn(None, insns)
        self.assertEqual(frame_size(insns), 0x100 + 0x50E0)

    def test_unresolvable_sp_immediate_fails_closed(self) -> None:
        # Skipping this would under-report the frame, the one unsafe direction.
        insns = [("addi", ["sp", "sp", "%lo(x)"])]
        self.assertIsNone(frame_size(insns))

    def test_unresolvable_lui_invalidates_stale_constant(self) -> None:
        # Without the invalidation this reported 20480 -- a confidently wrong
        # frame built from a register the failed `lui` was meant to overwrite.
        insns = [
            ("lui", ["t0", "0x5"]),
            ("lui", ["t0", "%hi(x)"]),
            ("sub", ["sp", "sp", "t0"]),
        ]
        self.assertIsNone(frame_size(insns))

    def test_unresolvable_addi_invalidates_stale_constant(self) -> None:
        insns = [
            ("lui", ["t0", "0x5"]),
            ("addi", ["t0", "t0", "%lo(x)"]),
            ("sub", ["sp", "sp", "t0"]),
        ]
        self.assertIsNone(frame_size(insns))

    def test_parse_multiple_functions(self) -> None:
        disasm = (
            "00000000 <func_a>:\n"
            "   0: 71 71       addi sp, sp, -16\n"
            "00000004 <func_b>:\n"
            "   4: 37 55 00 00 lui t0, 5\n"
            "   8: 13 05 05 40 addi t0, t0, 1024\n"
            "   c: 33 81 51 40 sub sp, sp, t0\n"
        )
        parsed = parse(disasm)
        self.assertEqual(parsed, {"func_a": 16, "func_b": 21504})

    # Shaped on `phy_xpd_tsens` in the X3 build: a 0x30-byte symbol followed
    # by two symbol-less libphy routines, each with its own 16-byte frame,
    # before the next symbol. Without the extents it read 48 B.
    PAST_SYMBOL_END = (
        "SYMBOL TABLE:\n"
        "40387010 g     F .rwtext.wifi\t00000030 phy_xpd_tsens\n"
        "4038704a l     F .rwtext.wifi\t00000008 .hidden helper\n"
        "\n"
        "40387010 <phy_xpd_tsens>:\n"
        "40387010: 1141         \taddi\tsp, sp, -0x10\n"
        "4038703c: 0141         \taddi\tsp, sp, 0x10\n"
        "4038703e: 8082         \tret\n"
        "40387040: 1141         \taddi\tsp, sp, -0x10\n"
        "403870be: 0141         \taddi\tsp, sp, 0x10\n"
        "403870c0: 8082         \tret\n"
        "403870c2: 1141         \taddi\tsp, sp, -0x10\n"
        "4038714a: 0141         \taddi\tsp, sp, 0x10\n"
        "4038714c: 8082         \tret\n"
        "4038714e <ram1_phy_wakeup_init>:\n"
        "4038714e: 1101         \taddi\tsp, sp, -0x20\n"
    )

    def test_function_stops_at_its_symbol_size(self) -> None:
        parsed = parse(self.PAST_SYMBOL_END)
        self.assertEqual(parsed["phy_xpd_tsens"], 16)
        self.assertEqual(parsed["ram1_phy_wakeup_init"], 32)

    def test_code_past_a_symbol_end_is_still_checked(self) -> None:
        self.assertEqual(parse(self.PAST_SYMBOL_END)["phy_xpd_tsens+0x30"], 32)
        unbounded = self.PAST_SYMBOL_END.replace(
            "403870c2: 1141         \taddi\tsp, sp, -0x10",
            "403870c2: 40b10133     \tsub\tsp, sp, a1",
        )
        self.assertIsNone(parse(unbounded)["phy_xpd_tsens+0x30"])

    def test_listing_without_symbol_table_runs_to_next_header(self) -> None:
        listing = self.PAST_SYMBOL_END.split("\n\n", 1)[1]
        self.assertEqual(parse(listing)["phy_xpd_tsens"], 48)

    def test_symbol_table_row_with_hidden_visibility(self) -> None:
        self.assertEqual(
            symbol_extents(self.PAST_SYMBOL_END),
            {(0x40387010, "phy_xpd_tsens"): 0x30, (0x4038704A, "helper"): 8},
        )


class TestUnresolvedClassification(unittest.TestCase):
    def test_xtensa_strict_rust_and_warns_unmangled(self) -> None:
        frames = {"_RNvRust": None, "ppTask": None, "_RNvFine": 1024, "sdk_ok": 512}
        self.assertEqual(classify_unresolved(frames, "xtensa"), (["_RNvRust"], ["ppTask"]))

    def test_riscv_retains_strict_unknown_policy(self) -> None:
        frames = {"unknown_driver": None, "compiled_fn": 512}
        self.assertEqual(classify_unresolved(frames, "riscv"), (["unknown_driver"], []))


class TestXtensaStackFrames(unittest.TestCase):
    def test_windowed_entry_and_explicit_extension(self) -> None:
        instructions = [
            ("entry", ["a1", "0x170"]),
            ("addi", ["a1", "a1", "-0x20"]),
            ("addi", ["a1", "a1", "0x20"]),
            ("retw.n", []),
        ]
        self.assertEqual(xtensa_frame_size(instructions), 0x190)

    def test_narrow_addi_legal_immediate(self) -> None:
        instructions = [
            ("entry", ["a1", "0x20"]),
            ("addi.n", ["a1", "a1", "-1"]),
            ("addi.n", ["a1", "a1", "1"]),
            ("retw.n", []),
        ]
        self.assertEqual(xtensa_frame_size(instructions), 0x21)

    def test_call0_abi_and_addmi(self) -> None:
        instructions = [
            ("addi", ["a1", "a1", "-0x10"]),
            ("addmi", ["a1", "a1", "-0x200"]),
            ("addi", ["a1", "a1", "0x10"]),
        ]
        self.assertEqual(xtensa_frame_size(instructions), 0x210)

    def test_register_adjustment_from_movi(self) -> None:
        instructions = [
            ("movi", ["a8", "0x100"]),
            ("slli", ["a8", "a8", "4"]),
            ("sub", ["a1", "a1", "a8"]),
            ("add.n", ["a1", "a1", "a8"]),
        ]
        self.assertEqual(xtensa_frame_size(instructions), 4096)

    def test_duplicate_local_symbol_names_keep_worst_or_unresolved(self) -> None:
        disassembly = """\
SYMBOL TABLE:
42000100 l     F .text\t00000010 dup_local
42000200 l     F .text\t00000010 dup_local

42000100 <dup_local>:
42000100: 36 81 01  entry a1, 0x100
42000103: 1d f0     retw.n

42000200 <dup_local>:
42000200: 36 21 00  entry a1, 0x20
42000203: 1d f0     retw.n
"""
        self.assertEqual(parse(disassembly, arch="xtensa")["dup_local"], 0x100)

    def test_internal_code_label_inside_sized_function_does_not_truncate(self) -> None:
        disassembly = """\
SYMBOL TABLE:
42000100 g     F .text\t00000010 _RNvCs_test_fn

42000100 <_RNvCs_test_fn>:
42000100: 36 21 00  entry a1, 0x20

42000104 <local_block>:
42000104: d2 11 e0  addmi a1, a1, -0x2000
42000107: 1d f0     retw.n
"""
        self.assertEqual(parse(disassembly, arch="xtensa")["_RNvCs_test_fn"], 0x2020)

    def test_signed_hex_twos_complement_immediates(self) -> None:
        self.assertEqual(
            xtensa_frame_size(
                [
                    ("entry", ["a1", "0x5000"]),
                    ("addmi", ["a1", "a1", "0xffffe000"]),
                    ("addmi", ["a1", "a1", "0x2000"]),
                ]
            ),
            0x7000,
        )
        self.assertEqual(
            xtensa_frame_size(
                [
                    ("entry", ["a1", "0x5000"]),
                    ("addmi", ["a1", "a1", "-0x2000"]),
                    ("addmi", ["a1", "a1", "0x2000"]),
                ]
            ),
            0x7000,
        )

    def test_untracked_stack_register_fails_closed(self) -> None:
        self.assertIsNone(xtensa_frame_size([("sub", ["a1", "a1", "a8"])]))
        self.assertIsNone(xtensa_frame_size([("movsp", ["a1", "a8"])]))
        self.assertIsNone(xtensa_frame_size([("entry", ["a1", "%hi(stack)"])]))

    def test_overwritten_constant_fails_closed(self) -> None:
        instructions = [
            ("movi", ["a8", "0x1000"]),
            ("l32i", ["a8", "a2", "0"]),
            ("sub", ["a1", "a1", "a8"]),
        ]
        self.assertIsNone(xtensa_frame_size(instructions))

    def test_identity_or_of_stack_pointer_is_not_a_stack_write(self) -> None:
        insns = [
            ("entry", ["a1", "0x40"]),
            ("or", ["a1", "a1", "a1"]),
        ]
        self.assertEqual(xtensa_frame_size(insns), 64)
        self.assertIsNone(xtensa_frame_size([("or", ["a1", "a2", "a1"])]))

    def test_store_of_stack_pointer_is_not_a_stack_write(self) -> None:
        instructions = [
            ("entry", ["a1", "0x20"]),
            ("s32i.n", ["a1", "a2", "0x0"]),
            ("bnez", ["a1", "0x20"]),
        ]
        self.assertEqual(xtensa_frame_size(instructions), 32)

    def test_xtensa_invalidates_registers_across_calls_and_branch_joins(self) -> None:
        call_clobbered = [
            ("entry", ["a1", "32"]),
            ("movi", ["a10", "16"]),
            ("call8", ["0x42001000 <helper>"]),
            ("sub", ["a1", "a1", "a10"]),
        ]
        self.assertIsNone(xtensa_frame_size(call_clobbered))

        branch_join_listing = (
            "SYMBOL TABLE:\n"
            "42001000 g     F .text\t00000014 branch_fn\n"
            "\n"
            "42001000 <branch_fn>:\n"
            "42001000: 004136          \tentry\ta1, 0x20\n"
            "42001003: 82a010          \tmovi\ta8, 0x100\n"
            "42001006: 881870          \tslli\ta8, a8, 0x7\n"
            "42001009: 021626          \tbeqz\ta2, 42001011 <branch_fn+0x11>\n"
            "4200100c: 82a001          \tmovi\ta8, 0x10\n"
            "42001011: c11890          \tsub\ta1, a1, a8\n"
        )
        self.assertEqual(parse(branch_join_listing, arch="xtensa"), {"branch_fn": None})

    def test_llvm_objdump_xtensa_entry_and_augmentation(self) -> None:
        listing = (
            "SYMBOL TABLE:\n"
            "42019db4 g     F .text\t00000008 xtensa_fn\n"
            "42019dbc g     F .text\t00000004 other_fn\n"
            "\n"
            "42019db4 <xtensa_fn>:\n"
            "42019db4: 02e136          \tentry\ta1, 0x170\n"
            "42019db7: 02c112          \taddi\ta1, a1, -0x20\n"
            "42019dba: 1d f0           \tretw.n\n"
            "42019dbc <other_fn>:\n"
            "42019dbc: 004136          \tentry\ta1, 0x10\n"
        )
        parsed = parse(listing, arch="xtensa")
        self.assertEqual(parsed, {"xtensa_fn": 0x190, "other_fn": 16})

    def test_xtensa_skips_untyped_literals_and_function_tail(self) -> None:
        listing = (
            "SYMBOL TABLE:\n"
            "42001000 g     F .text\t00000004 live_fn\n"
            "42001004 g     O .text\t00000008 data_bytes\n"
            "\n"
            "42001000 <live_fn>:\n"
            "42001000: 004136          \tentry\ta1, 0x10\n"
            "42001004: 123456          \tl32r\ta1, 0xdead\n"
            "42001004 <data_bytes>:\n"
            "42001004: 654321          \tor\ta1, a2, a2\n"
        )
        self.assertEqual(parse(listing, arch="xtensa"), {"live_fn": 16})

    def test_gnu_xtensa_symbol_table_is_recognized(self) -> None:
        table = "42019db4 g     F .text  00000008 xtensa_fn\n"
        self.assertEqual(symbol_extents(table), {(0x42019DB4, "xtensa_fn"): 8})

    def test_riscv_default_is_unchanged(self) -> None:
        listing = "40380190 <riscv_fn>:\n40380190: 94410113     \taddi\tsp, sp, -0x6bc\n"
        self.assertEqual(parse(listing), {"riscv_fn": 0x6BC})

    def test_xtensa_classify_unresolved_fails_closed_for_rust_and_runtime(self) -> None:
        frames: dict[str, int | None] = {
            "_RNvCs1234_3foo3bar": None,
            "_ZN3foo3bar17h1234567890abcdefE": None,
            "main": None,
            "__user_exception": None,
            "__level_1_interrupt": None,
            "ppTask": None,
            "ppCalTkipMic": None,
            "resolved_fn": 64,
        }
        blocking, warned = classify_unresolved(frames, "xtensa")
        self.assertEqual(
            blocking,
            [
                "_RNvCs1234_3foo3bar",
                "_ZN3foo3bar17h1234567890abcdefE",
                "main",
                "__user_exception",
                "__level_1_interrupt",
            ],
        )
        self.assertEqual(warned, ["ppTask"])

    # A handler that upstream renames must fail the gate, not leave it.
    def test_xtensa_main_requires_every_fail_closed_symbol(self) -> None:
        def run_gate(names: list[str]) -> tuple[int, str]:
            table, code = ["SYMBOL TABLE:"], []
            for i, name in enumerate(names):
                addr = 0x42000000 + 0x10 * i
                table.append(f"{addr:08x} g     F .text\t00000003 {name}")
                code.append(f"{addr:08x} <{name}>:\n{addr:08x}:\t004136 \tentry\ta1, 32\n")
            with tempfile.TemporaryDirectory() as tmp:
                path = os.path.join(tmp, "listing.txt")
                with open(path, "w") as handle:
                    handle.write("\n".join(table + code))
                stderr = io.StringIO()
                with (
                    mock.patch.object(sys, "argv", ["stack_frames.py", path, "--arch", "xtensa"]),
                    contextlib.redirect_stdout(io.StringIO()),
                    contextlib.redirect_stderr(stderr),
                ):
                    return main(), stderr.getvalue()

        rust = [f"_RNvCs1234_3foo{i}" for i in range(100)]
        handlers = sorted(XTENSA_FAIL_CLOSED_UNMANGLED)
        self.assertEqual(run_gate(rust + handlers), (0, ""))
        status, message = run_gate(rust + [n for n in handlers if n != "__user_exception"])
        self.assertEqual(status, 2)
        self.assertIn("not in the ELF as sized functions: __user_exception\n", message)


if __name__ == "__main__":
    sys.exit(main())
