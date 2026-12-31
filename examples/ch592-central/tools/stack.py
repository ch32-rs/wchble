"""Check the linked RV32 CP image with LLVM tools. See README for assumptions."""

from collections import defaultdict
from functools import cache
import re
import subprocess
import sys


def llvm(tool, *args):
    return subprocess.check_output(["llvm-" + tool, *args, sys.argv[1]], text=True)


def frames():
    report = llvm("readobj", "--stack-sizes")
    emitted = {}
    for names, size in re.findall(r"Functions: \[(.*?)\]\s+Size: (\w+)", report):
        for name in names.split(", "):
            emitted[name] = int(size, 0)
    return emitted


def disassemble():
    # Local .Lpcrel labels can appear in the middle of a function.
    sizes = {}
    edges = defaultdict(set)
    indirect = 0
    for line in llvm("objdump", "-d", "--no-show-raw-insn").splitlines():
        if label := re.fullmatch(r"[0-9a-f]+ <([^.].*)>:", line):
            name = label[1]
            sizes[name] = 0
        elif dec := re.search(r"\baddi\s+sp, sp, -(\w+)", line):
            # LLVM may split a frame across two negative immediate adds.
            if name != "handle_reset":  # auipc + addi initializes sp
                sizes[name] += int(dec[1], 0)
        elif re.search(r"\b(sub|andi|add)\s+sp,", line):
            raise ValueError(f"review dynamic stack adjustment in {name}: {line}")
        elif branch := re.search(r"\b(jalr?|jr?)\s+([^<]*)(?:<(.+)>)?$", line):
            target = branch[3]
            if target is None:
                indirect += 1
            elif not target.startswith(".") and "+" not in target and target != name:
                edges[name].add(target)
    print(f"{indirect} indirect jumps/calls excluded")
    return sizes, edges


def audit(sizes, edges, names, verbose=True):
    @cache
    def path(name):
        total, chain = max((path(c) for c in edges[name]), default=(0, []))
        return sizes[name] + total, [name] + chain

    tasks = [
        k for k in sizes
        if "TaskStorage" in names[k] and re.search(r"::poll(?:::h[0-9a-f]+)?$", names[k])
    ]
    if len(tasks) != 7:
        raise ValueError(f"expected seven Embassy poll roots, got {len(tasks)}")
    for root in ["main", "TMR0", *tasks]:
        total, chain = path(root)
        if verbose:
            print(f"{total:4}  " + " -> ".join(f"{names[n]} ({sizes[n]})" for n in chain))
    return path("main")[0] + max(path(t)[0] for t in tasks) + path("TMR0")[0]


raw = llvm("nm", "--defined-only", "--no-sort").splitlines()
pretty = llvm("nm", "--defined-only", "--no-sort", "--demangle").splitlines()
names = {r.split()[2]: p.split(maxsplit=2)[2] for r, p in zip(raw, pretty)}
symbols = {line.split()[2]: int(line.split()[0], 16) for line in raw}
gap = symbols["_stack_start"] - symbols["_ebss"]
print(f"gap {gap} B")
sizes, edges = disassemble()
print("Disassembly")
budget = audit(sizes, edges, names)
if "--release-only" not in sys.argv:
    emitted = frames()
    # Interrupt trampolines are assembly. Compare every compiler frame,
    # including split prologues, before using the metadata.
    for f, size in sizes.items():
        if f in ("GPIO_A", "GPIO_B", "TMR0", "_exception_handler"):
            emitted[f] = size
        elif emitted.get(f, 0) != size:
            raise ValueError(f"{names[f]}: metadata {emitted.get(f)}, decoded {size}")
    if audit(emitted, edges, names, verbose=False) != budget:
        raise ValueError("path totals disagree")
    print("Compiler metadata agrees, including assembly stubs from disassembly")
print(f"Direct estimate {budget} B, link reserve 6144 B, gap {gap} B")
if not budget <= 6144 <= gap or symbols["_stack_start"] != 0x20006800:
    raise SystemExit("CH592 stack budget exceeded")
