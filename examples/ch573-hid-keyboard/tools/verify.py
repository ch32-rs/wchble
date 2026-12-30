"""Verify the unencrypted CH573 keyboard with BlueZ's interactive btgatt-client."""

import argparse
import os
import re
import select
import signal
import subprocess
import time

REPORT_MAP = bytes.fromhex(
    "05010906a101050719e029e71500250175019508810295017508810195057501"
    "050819012905910295017503910195067508150025650507190029658100c0"
)
NOTICE = r"Handle Value Not/Ind: (0x\w+) - \(8 bytes\): ((?:[\da-f]{2} ){8})"


def check(ok, label):
    if not ok:
        raise RuntimeError(label)


class Client:
    def __init__(self, proc, paced):
        self.paced = paced
        self.proc = proc
        self.buffer = ""

    def send(self, command):
        self.proc.stdin.write((command + "\n").encode())
        self.proc.stdin.flush()

    def expect(self, pattern, timeout=4):
        deadline = time.monotonic() + timeout
        while True:
            match = re.search(pattern, self.buffer, flags=re.I)
            if match:
                self.buffer = self.buffer[match.end():]
                return match
            left = deadline - time.monotonic()
            if left <= 0 or not select.select([self.proc.stdout], [], [], left)[0]:
                raise TimeoutError(f"waiting for {pattern}")
            chunk = os.read(self.proc.stdout.fileno(), 8192)
            check(chunk, "btgatt-client exited")
            self.buffer += chunk.decode(errors="replace")

    def read(self, handle, expected, long=False):
        if long:
            self.send(f"read-long-value {handle} 0")
        else:
            self.send(f"read-value {handle}")
        match = self.expect(r"Read value \(\d+ bytes\): ([0-9a-f ]+)\r?\n")
        check(bytes.fromhex(match[1]) == expected, f"unexpected value at {handle}")

    def write(self, handle, value, command=True):
        flag = "-w " if command else ""
        self.send(f"write-value {flag}{handle} {value:02x}")
        self.expect("Write command sent" if command else "Write successful")

        # A Write Command has no ATT response. Optionally leave time for
        # the Host to drain it before queueing a read in the same event.
        if command and self.paced:
            time.sleep(0.15)

    def notice(self, handle):
        match = self.expect(NOTICE)
        check(match[1] == handle and bytes.fromhex(match[2]) == bytes(8), "wrong input report")


def exercise(c):
    c.expect("GATT discovery procedures complete", timeout=15)
    # Fixture handles below are the ATT value handles, not BlueZ object indices.
    table = c.expect(r"([\s\S]*?uuid: 00002a32-)")[1]
    for service in ("1800", "1801", "180a", "180f", "1812"):
        check(f"uuid: 0000{service}-" in table, f"missing service {service}")
    for uuid in ("2a24", "2a50", "2a19", "2a4a", "2a4b", "2a4c", "2a4e", "2a22", "2a32"):
        check(f"uuid: 0000{uuid}-" in table, f"missing characteristic {uuid}")
    check(table.count("uuid: 00002a4d-") == 2, "missing report")
    check(table.count("uuid: 00002908-") == 2, "missing report reference")
    check(table.count("uuid: 00002902-") == 2, "missing CCCD")
    c.read("0x0011", bytes.fromhex("11010000"))
    c.read("0x0013", REPORT_MAP, long=True)
    c.read("0x0009", b"ch573-hid-keyboard")
    c.read("0x000b", bytes.fromhex("02091273570001"))
    c.read("0x000e", bytes([100]))
    c.read("0x001b", b"\x00\x01")
    c.read("0x001e", b"\x00\x02")
    mode, control = "0x0017", "0x0015"
    inp, out, boot_in, boot_out = "0x0019", "0x001d", "0x0020", "0x0023"
    c.read(mode, b"\x01")
    for handle in (inp, boot_in):
        c.read(handle, bytes(8))
    for handle in (out, boot_out):
        c.read(handle, bytes(1))
    for handle in ("0x001a", "0x0021"):
        c.read(handle, bytes(2))
    print("discovery, Report Map, DIS, Battery and initial state passed", flush=True)
    for handle in (inp, boot_in):
        c.send(f"register-notify {handle}")
        c.expect("Registered notify handler!")
    c.notice(inp)
    c.write(out, 2, command=False)
    c.read(out, b"\x02")
    c.read(boot_out, b"\x02")
    c.write(mode, 0)
    c.read(mode, b"\x00")
    c.notice(boot_in)
    c.write(boot_out, 4)
    c.read(boot_out, b"\x04")
    c.read(out, b"\x04")
    c.write(control, 0)
    c.read(mode, b"\x00")
    try:
        c.expect(NOTICE, 1.1)
    except TimeoutError:
        pass
    else:
        raise RuntimeError("notification during suspend")
    c.write(control, 1)
    c.notice(boot_in)
    c.write(mode, 1)
    c.read(mode, b"\x01")
    c.notice(inp)
    # Leave Boot mode and LED state set to check reset on the next link.
    c.write(mode, 0)
    c.read(mode, b"\x00")
    print("LED writes, both notification paths, suspend and resume passed", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("address", help="random-static address of the test keyboard")
    parser.add_argument("--paced", action="store_true",
                        help="wait 150 ms after each ATT Write Command")
    args = parser.parse_args()
    if not re.fullmatch(r"(?i)[c-f][0-9a-f](:[0-9a-f]{2}){5}", args.address):
        parser.error("expected a random-static BLE address")
    for cycle in range(1, 4):
        print(f"cycle {cycle}", flush=True)
        command = ["stdbuf", "-oL", "-eL", "btgatt-client", "-d", args.address,
                   "-t", "random", "-s", "low", "-m", "23"]
        with subprocess.Popen(command, stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                              stderr=subprocess.STDOUT) as proc:
            try:
                exercise(Client(proc, args.paced))
            finally:
                proc.send_signal(signal.SIGINT)
                try:
                    proc.wait(timeout=3)
                except subprocess.TimeoutExpired:
                    proc.kill()
        # Give Linux time to close the ACL after its last ATT socket closes.
        time.sleep(4)


if __name__ == "__main__":
    main()
