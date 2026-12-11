# SPDX-License-Identifier: MPL-2.0
"""OS-specific locks shared with the Rust runtime and trusted subprocess control."""
from contextlib import contextmanager
import os
from pathlib import Path
import platform
import signal
import subprocess
import time


def state_base():
    if os.environ.get("XDG_STATE_HOME"):
        return Path(os.environ["XDG_STATE_HOME"])
    if os.name == "nt":
        return Path(os.environ["LOCALAPPDATA"])
    return Path.home() / ".local/state"


def lock_file(handle, *, shared=False, blocking=True):
    if os.name != "nt":
        import fcntl
        flags = fcntl.LOCK_SH if shared else fcntl.LOCK_EX
        fcntl.flock(handle, flags | (0 if blocking else fcntl.LOCK_NB))
        return
    # Lock the same byte range covered by Rust's File::lock. A separate lock
    # file prevents Windows mandatory byte-range locks from blocking trace readers.
    import msvcrt
    import errno
    handle.seek(0)
    while True:
        try:
            # Exclusive locks for readers too: conservative, never less isolated.
            msvcrt.locking(handle.fileno(), msvcrt.LK_NBLCK, 1)
            return
        except OSError as error:
            if not blocking or error.errno not in (errno.EACCES, errno.EAGAIN):
                raise
            time.sleep(0.05)


def trace_lock(path):
    return Path(path).with_suffix(".trace-lock")


def clean_environment():
    keys = ["PATH", "LANG", "LC_ALL", "EVOLITH_SANDBOX_PYTHON"]
    if os.name == "nt":
        keys += ["SystemRoot", "WINDIR", "TEMP", "TMP", "COMSPEC", "PATHEXT", "EVOLITH_SANDBOX_PYTHON"]
    return {key: os.environ[key] for key in keys if key in os.environ}


@contextmanager
def child_job(process):
    """Kill the trusted CLI's process tree on Windows; Unix uses a process group."""
    if os.name != "nt":
        yield
        return
    import ctypes as c
    from ctypes import wintypes as w
    kernel = c.WinDLL("kernel32", use_last_error=True)
    kernel.CreateJobObjectW.argtypes = [c.c_void_p, w.LPCWSTR]
    kernel.CreateJobObjectW.restype = w.HANDLE
    kernel.SetInformationJobObject.argtypes = [w.HANDLE, c.c_int, c.c_void_p, w.DWORD]
    kernel.SetInformationJobObject.restype = w.BOOL
    kernel.AssignProcessToJobObject.argtypes = [w.HANDLE, w.HANDLE]
    kernel.AssignProcessToJobObject.restype = w.BOOL
    kernel.CloseHandle.argtypes = [w.HANDLE]
    kernel.CloseHandle.restype = w.BOOL

    class Basic(c.Structure):
        _fields_ = [("PerProcessUserTimeLimit", c.c_int64), ("PerJobUserTimeLimit", c.c_int64),
                    ("LimitFlags", w.DWORD), ("MinimumWorkingSetSize", c.c_size_t),
                    ("MaximumWorkingSetSize", c.c_size_t), ("ActiveProcessLimit", w.DWORD),
                    ("Affinity", c.c_size_t), ("PriorityClass", w.DWORD), ("SchedulingClass", w.DWORD)]

    class Limits(c.Structure):
        _fields_ = [("BasicLimitInformation", Basic), ("IoInfo", c.c_uint64 * 6),
                    ("ProcessMemoryLimit", c.c_size_t), ("JobMemoryLimit", c.c_size_t),
                    ("PeakProcessMemoryUsed", c.c_size_t), ("PeakJobMemoryUsed", c.c_size_t)]

    job = kernel.CreateJobObjectW(None, None)
    try:
        if not job:
            raise c.WinError(c.get_last_error())
        limits = Limits()
        limits.BasicLimitInformation.LimitFlags = 0x2000  # JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
        if not kernel.SetInformationJobObject(job, 9, c.byref(limits), c.sizeof(limits)):
            raise c.WinError(c.get_last_error())
        if process.poll() is None and not kernel.AssignProcessToJobObject(job, int(process._handle)):
            raise c.WinError(c.get_last_error())
        yield
    except BaseException:
        if process.poll() is None:
            process.kill()
        raise
    finally:
        if job:
            kernel.CloseHandle(job)


def kill_tree(process):
    if os.name == "nt":
        # The enclosing Job Object is closed before communicate() drains pipes.
        if process.poll() is None:
            process.kill()
    else:
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass


def environment():
    from common import call, runtime_version
    backend = call(["platform"])
    versions = {"python": platform.python_version()}
    for label, command in (("git", ["git", "--version"]), ("bubblewrap", ["bwrap", "--version"])):
        if label == "bubblewrap" and platform.system() != "Linux":
            continue
        try:
            versions[label] = subprocess.check_output(command, stderr=subprocess.DEVNULL, text=True, timeout=5).strip()
        except (OSError, subprocess.SubprocessError):
            versions[label] = "unavailable"
    return {"os": platform.system(), "os_version": platform.platform(),
            "architecture": platform.machine(), "runtime": runtime_version(),
            "toolchain": versions, "sandbox": backend,
            "sandbox_preflight_passed": True, "benchmark_environment": "native"}
