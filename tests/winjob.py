"""Shared Windows Job Object helpers for conformance and compat test runners."""
import os
import signal
import subprocess

DETACHED_PROCESS = 0x00000008
CREATE_NO_WINDOW = 0x08000000

if os.name == "nt":
    import ctypes
    from ctypes import wintypes

    _k32 = ctypes.WinDLL("kernel32", use_last_error=True)
    _ntdll = ctypes.WinDLL("ntdll")

    class _IoCounters(ctypes.Structure):
        _fields_ = [
            (n, ctypes.c_ulonglong)
            for n in (
                "ReadOperationCount",
                "WriteOperationCount",
                "OtherOperationCount",
                "ReadTransferCount",
                "WriteTransferCount",
                "OtherTransferCount",
            )
        ]

    class _BasicLimit(ctypes.Structure):
        _fields_ = [
            ("PerProcessUserTimeLimit", ctypes.c_int64),
            ("PerJobUserTimeLimit", ctypes.c_int64),
            ("LimitFlags", wintypes.DWORD),
            ("MinimumWorkingSetSize", ctypes.c_size_t),
            ("MaximumWorkingSetSize", ctypes.c_size_t),
            ("ActiveProcessLimit", wintypes.DWORD),
            ("Affinity", ctypes.c_size_t),
            ("PriorityClass", wintypes.DWORD),
            ("SchedulingClass", wintypes.DWORD),
        ]

    class _ExtendedLimit(ctypes.Structure):
        _fields_ = [
            ("BasicLimitInformation", _BasicLimit),
            ("IoInfo", _IoCounters),
            ("ProcessMemoryLimit", ctypes.c_size_t),
            ("JobMemoryLimit", ctypes.c_size_t),
            ("PeakProcessMemoryUsed", ctypes.c_size_t),
            ("PeakJobMemoryUsed", ctypes.c_size_t),
        ]

    class _BasicAccounting(ctypes.Structure):
        _fields_ = [
            ("TotalUserTime", ctypes.c_int64),
            ("TotalKernelTime", ctypes.c_int64),
            ("ThisPeriodTotalUserTime", ctypes.c_int64),
            ("ThisPeriodTotalKernelTime", ctypes.c_int64),
            ("TotalPageFaultCount", wintypes.DWORD),
            ("TotalProcesses", wintypes.DWORD),
            ("ActiveProcesses", wintypes.DWORD),
            ("TotalTerminatedProcesses", wintypes.DWORD),
        ]

    _k32.CreateJobObjectW.restype = wintypes.HANDLE
    _k32.CreateJobObjectW.argtypes = [wintypes.LPVOID, wintypes.LPCWSTR]
    _k32.SetInformationJobObject.argtypes = [
        wintypes.HANDLE,
        ctypes.c_int,
        wintypes.LPVOID,
        wintypes.DWORD,
    ]
    _k32.QueryInformationJobObject.argtypes = [
        wintypes.HANDLE,
        ctypes.c_int,
        wintypes.LPVOID,
        wintypes.DWORD,
        wintypes.LPVOID,
    ]
    _k32.AssignProcessToJobObject.argtypes = [wintypes.HANDLE, wintypes.HANDLE]
    _k32.TerminateJobObject.argtypes = [wintypes.HANDLE, wintypes.UINT]
    _k32.CloseHandle.argtypes = [wintypes.HANDLE]
    _ntdll.NtResumeProcess.argtypes = [wintypes.HANDLE]

    _JOB_BASIC_ACCOUNTING = 1
    _JOB_BASIC_PROCESS_ID_LIST = 3
    _JOB_EXTENDED_LIMIT = 9
    _KILL_ON_JOB_CLOSE = 0x2000
    _CREATE_SUSPENDED = 0x4

    def _check(ok, what):
        if not ok:
            raise OSError(ctypes.get_last_error(), what)

    class ProcessTree:
        """A process started suspended inside a Windows Job Object."""

        def __init__(self, argv, creationflags=0, **popen_kwargs):
            self.job = _k32.CreateJobObjectW(None, None)
            _check(self.job, "CreateJobObjectW")
            self.set_kill_on_close(True)
            self.proc = subprocess.Popen(
                argv, creationflags=creationflags | _CREATE_SUSPENDED, **popen_kwargs
            )
            handle = wintypes.HANDLE(int(self.proc._handle))
            _check(_k32.AssignProcessToJobObject(self.job, handle), "AssignProcessToJobObject")
            _ntdll.NtResumeProcess(handle)

        def set_kill_on_close(self, on):
            info = _ExtendedLimit()
            info.BasicLimitInformation.LimitFlags = _KILL_ON_JOB_CLOSE if on else 0
            _check(
                _k32.SetInformationJobObject(
                    self.job, _JOB_EXTENDED_LIMIT, ctypes.byref(info), ctypes.sizeof(info)
                ),
                "SetInformationJobObject",
            )

        def accounting(self):
            acct = _BasicAccounting()
            _k32.QueryInformationJobObject(
                self.job, _JOB_BASIC_ACCOUNTING, ctypes.byref(acct), ctypes.sizeof(acct), None
            )
            return acct.TotalProcesses, acct.ActiveProcesses

        def processes(self):
            """The command lines of the processes still in the job."""
            buf = (ctypes.c_size_t * 1025)()
            if not _k32.QueryInformationJobObject(
                self.job, _JOB_BASIC_PROCESS_ID_LIST, buf, ctypes.sizeof(buf), None
            ):
                return []
            pids = [str(buf[1 + i]) for i in range(min(buf[0] >> 32, 1024))]
            if not pids:
                return []
            ps = (
                "Get-CimInstance Win32_Process | Where-Object { @("
                + ",".join(pids)
                + ") -contains $_.ProcessId } | "
                "ForEach-Object { [string]$_.ProcessId + ' (parent ' + $_.ParentProcessId + ') ' + $_.CommandLine }"
            )
            out = subprocess.run(["powershell", "-NoProfile", "-Command", ps], capture_output=True)
            return out.stdout.decode("utf-8", "replace").splitlines()

        def terminate(self):
            _k32.TerminateJobObject(self.job, 1)

        def close(self):
            if self.job:
                _k32.CloseHandle(self.job)
                self.job = None

        def kill_all(self):
            self.terminate()
            self.proc.wait()
            self.close()

else:

    class ProcessTree:
        """POSIX stand-in for local runs: a new session, killed as a group."""

        def __init__(self, argv, creationflags=0, **popen_kwargs):
            del creationflags
            self.proc = subprocess.Popen(argv, start_new_session=True, **popen_kwargs)

        def set_kill_on_close(self, on):
            del on

        def accounting(self):
            return None, None

        def processes(self):
            return []

        def terminate(self):
            try:
                os.killpg(self.proc.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass

        def close(self):
            pass

        def kill_all(self):
            self.terminate()
            self.proc.wait()


def run_in_job(argv, timeout, creationflags=DETACHED_PROCESS, **kw):
    """Runs `argv` inside a Job Object and returns (stdout, stderr, code).

    On a normal exit, leftover descendants stay alive; on a timeout, the entire job is
    terminated before `subprocess.TimeoutExpired` is re-raised.
    """
    if os.name != "nt":
        p = subprocess.run(argv, capture_output=True, timeout=timeout, **kw)
        return p.stdout, p.stderr, p.returncode
    tree = ProcessTree(
        argv,
        creationflags=creationflags,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        **kw,
    )
    try:
        out, err = tree.proc.communicate(timeout=timeout)
        tree.set_kill_on_close(False)
        return out, err, tree.proc.returncode
    except subprocess.TimeoutExpired:
        tree.terminate()
        out, err = tree.proc.communicate()
        raise subprocess.TimeoutExpired(argv, timeout, output=out, stderr=err) from None
    finally:
        tree.close()
