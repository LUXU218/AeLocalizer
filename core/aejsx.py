"""AE 启动入口使用的 Windows 进程路径查询。"""


def exe_of_pid(pid):
    """取进程映像全路径; 失败返回空串。"""
    try:
        import ctypes
        from ctypes import wintypes as wt

        k = ctypes.WinDLL("kernel32", use_last_error=True)
        k.OpenProcess.restype = ctypes.c_void_p
        h = k.OpenProcess(0x1000, False, int(pid))
        if not h:
            return ""
        try:
            buf = ctypes.create_unicode_buffer(1024)
            size = wt.DWORD(1024)
            if not k.QueryFullProcessImageNameW(ctypes.c_void_p(h), 0, buf, ctypes.byref(size)):
                return ""
            return buf.value
        finally:
            k.CloseHandle(ctypes.c_void_p(h))
    except Exception:
        return ""
