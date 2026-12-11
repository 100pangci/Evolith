# SPDX-License-Identifier: MPL-2.0
"""Minimal native Windows ConPTY driver for the interactive integration tests."""
import ctypes as c
from ctypes import wintypes as w
import os
import subprocess
import time

k = c.WinDLL("kernel32", use_last_error=True)


def api(name, args, result=w.BOOL):
    function = getattr(k, name)
    function.argtypes = args
    function.restype = result
    return function


class Coord(c.Structure):
    _fields_ = [("X", c.c_short), ("Y", c.c_short)]


class Startup(c.Structure):
    _fields_ = [("cb", w.DWORD), ("lpReserved", w.LPWSTR), ("lpDesktop", w.LPWSTR),
                ("lpTitle", w.LPWSTR), ("dwX", w.DWORD), ("dwY", w.DWORD), ("dwXSize", w.DWORD),
                ("dwYSize", w.DWORD), ("dwXCountChars", w.DWORD), ("dwYCountChars", w.DWORD),
                ("dwFillAttribute", w.DWORD), ("dwFlags", w.DWORD), ("wShowWindow", w.WORD),
                ("cbReserved2", w.WORD), ("lpReserved2", c.c_void_p), ("hStdInput", w.HANDLE),
                ("hStdOutput", w.HANDLE), ("hStdError", w.HANDLE)]


class StartupEx(c.Structure):
    _fields_ = [("startup", Startup), ("attributes", c.c_void_p)]


class ProcessInfo(c.Structure):
    _fields_ = [("process", w.HANDLE), ("thread", w.HANDLE), ("pid", w.DWORD), ("tid", w.DWORD)]


close = api("CloseHandle", [w.HANDLE])
get_std = api("GetStdHandle", [w.DWORD], w.HANDLE)
set_std = api("SetStdHandle", [w.DWORD, w.HANDLE])
create_pipe = api("CreatePipe", [c.POINTER(w.HANDLE), c.POINTER(w.HANDLE), c.c_void_p, w.DWORD])
create_pty = api("CreatePseudoConsole", [Coord, w.HANDLE, w.HANDLE, w.DWORD, c.POINTER(w.HANDLE)], c.c_long)
resize_pty = api("ResizePseudoConsole", [w.HANDLE, Coord], c.c_long)
close_pty = api("ClosePseudoConsole", [w.HANDLE], None)
init_attrs = api("InitializeProcThreadAttributeList", [c.c_void_p, w.DWORD, w.DWORD, c.POINTER(c.c_size_t)])
update_attrs = api("UpdateProcThreadAttribute", [c.c_void_p, w.DWORD, c.c_size_t, c.c_void_p, c.c_size_t, c.c_void_p, c.c_void_p])
delete_attrs = api("DeleteProcThreadAttributeList", [c.c_void_p], None)
create_process = api("CreateProcessW", [w.LPCWSTR, w.LPWSTR, c.c_void_p, c.c_void_p, w.BOOL, w.DWORD,
                                        c.c_void_p, w.LPCWSTR, c.POINTER(StartupEx), c.POINTER(ProcessInfo)])
peek = api("PeekNamedPipe", [w.HANDLE, c.c_void_p, w.DWORD, c.c_void_p, c.POINTER(w.DWORD), c.c_void_p])
read_file = api("ReadFile", [w.HANDLE, c.c_void_p, w.DWORD, c.POINTER(w.DWORD), c.c_void_p])
write_file = api("WriteFile", [w.HANDLE, c.c_void_p, w.DWORD, c.POINTER(w.DWORD), c.c_void_p])
wait = api("WaitForSingleObject", [w.HANDLE, w.DWORD], w.DWORD)
exit_code = api("GetExitCodeProcess", [w.HANDLE, c.POINTER(w.DWORD)])
terminate = api("TerminateProcess", [w.HANDLE, w.DWORD])


def checked(result):
    if not result:
        raise c.WinError(c.get_last_error())


def pipe():
    left, right = w.HANDLE(), w.HANDLE()
    checked(create_pipe(c.byref(left), c.byref(right), None, 0))
    return left, right


class ConPTY:
    def __init__(self, flags, env, cwd):
        from test_end_to_end import BIN
        self.output = bytearray()
        self.child = self
        self.frame_size = (36, 124)
        pin, self.input = pipe()
        self.reader, pout = pipe()
        self.pty = w.HANDLE()
        try:
            if create_pty(Coord(124, 36), pin, pout, 0, c.byref(self.pty)) != 0:
                raise RuntimeError("CreatePseudoConsole failed")
        finally:
            close(pin)
            close(pout)
        size = c.c_size_t()
        init_attrs(None, 1, 0, c.byref(size))
        allocation = c.create_string_buffer(size.value)
        checked(init_attrs(allocation, 1, 0, c.byref(size)))
        try:
            # HPCON is the value of the attribute, not a HANDLE*.
            checked(update_attrs(allocation, 0, 0x00020016, self.pty, c.sizeof(w.HANDLE), None, None))
            info = ProcessInfo()
            startup = StartupEx()
            startup.startup.cb = c.sizeof(startup)
            startup.attributes = c.cast(allocation, c.c_void_p)
            command = c.create_unicode_buffer(subprocess.list2cmdline([str(BIN), *map(str, flags)]))
            block = c.create_unicode_buffer("\0".join(f"{key}={value}" for key, value in sorted(env.items(), key=lambda p: p[0].upper())) + "\0\0")
            # A CI runner can supply redirected standard handles even when
            # bInheritHandles is false. Clear them so the child gets ConPTY.
            kinds = [0xFFFFFFF6, 0xFFFFFFF5, 0xFFFFFFF4]
            saved = [get_std(kind) for kind in kinds]
            try:
                for kind in kinds:
                    checked(set_std(kind, None))
                checked(create_process(str(BIN), command, None, None, False, 0x00080000 | 0x00000400,
                                       block, str(cwd), c.byref(startup), c.byref(info)))
            finally:
                for kind, original in zip(kinds, saved):
                    checked(set_std(kind, original))
            self.process = info.process
            close(info.thread)
        finally:
            delete_attrs(allocation)

    def resize(self, height, width):
        if resize_pty(self.pty, Coord(width, height)) != 0:
            raise RuntimeError("ResizePseudoConsole failed")

    def read(self, timeout=0.1):
        deadline = time.monotonic() + timeout
        while True:
            amount = w.DWORD()
            if not peek(self.reader, None, 0, None, c.byref(amount), None):
                return
            if amount.value:
                buf = c.create_string_buffer(min(amount.value, 65536))
                count = w.DWORD()
                checked(read_file(self.reader, buf, len(buf), c.byref(count), None))
                self.output.extend(buf.raw[:count.value])
                return
            if time.monotonic() >= deadline:
                return
            time.sleep(.01)

    def send(self, value):
        data = value.encode() if isinstance(value, str) else value
        count = w.DWORD()
        checked(write_file(self.input, data, len(data), c.byref(count), None))

    def poll(self):
        if wait(self.process, 0) == 0x102:
            return None
        code = w.DWORD()
        checked(exit_code(self.process, c.byref(code)))
        return code.value

    def wait(self, predicate, timeout=25):
        start = time.monotonic()
        while time.monotonic() - start < timeout:
            self.read()
            if predicate():
                return
            if self.poll() is not None:
                self.read(0)
                if predicate():
                    return
                break
        raise AssertionError(f"condition not met; exit={self.poll()}\n{self.output[-3500:]!r}")

    def close(self):
        if self.poll() is None:
            self.send(b"\x11")
            deadline = time.monotonic() + 5
            while self.poll() is None and time.monotonic() < deadline:
                self.read()
            if self.poll() is None:
                terminate(self.process, 1)
                wait(self.process, 5000)
        self.read(0)
        close(self.input)
        close(self.reader)  # prevent ClosePseudoConsole blocking on an undrained pipe
        close_pty(self.pty)
        close(self.process)
