"""measure.py PROGRAM PICTURES: time (first and median of 11, file to sRGB pixels) and peak memory (a new process per
picture, the program alone taken off) of Windows' codecs and heifer, on 1 thread and on all."""
import ctypes, glob, os, subprocess, sys
from ctypes import wintypes

program, pictures = os.path.abspath(sys.argv[1]), sys.argv[2]


class Counters(ctypes.Structure):
    _fields_ = [("cb", wintypes.DWORD), ("faults", wintypes.DWORD)] + [
        (name, ctypes.c_size_t)
        for name in ("peak_set", "set", "a", "b", "c", "d", "pagefile", "peak_pagefile", "private")
    ]


read = ctypes.windll.kernel32.K32GetProcessMemoryInfo
read.argtypes = [wintypes.HANDLE, ctypes.POINTER(Counters), wintypes.DWORD]


def run(*args):
    process = subprocess.Popen([program, *map(str, args)], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    out = process.communicate()[0].strip()
    memory = Counters(cb=ctypes.sizeof(Counters))
    read(int(process._handle), ctypes.byref(memory), memory.cb)
    return out, memory.peak_set / 2**20, memory.peak_pagefile / 2**20


print("cores", os.cpu_count())
for path in sorted(glob.glob(pictures + "/*")):
    name = os.path.basename(path)
    if not name.endswith((".avif", ".heic")):
        continue
    big = name[0].isdigit()
    if not big:
        print(name, "| same pixels?", run("same", path)[0])
    _, set0, private0 = run("idle", path)
    for who, threads in ("windows", 0), ("heifer", 0), ("heifer", 1):
        out, peak, private = run(who, path, threads, 1)
        time = "" if big else run(who, path, threads, 11)[0]
        print(f"{name}\t{who}\t{threads or 'all'}\tone: {out}\tpeak set {peak - set0:.0f} MiB\tpeak private {private - private0:.0f} MiB\t{time}", flush=True)
    if big:
        for limit in 128, 100000:
            out, peak, private = run("heifer", path, 0, 1, limit)
            print(f"{name}\theifer, limit {limit} MiB\t{out}\tpeak set {peak - set0:.0f} MiB\tpeak private {private - private0:.0f} MiB", flush=True)
