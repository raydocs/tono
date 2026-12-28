"""Startup time, memory and size of a desktop app, the same way for every app.

python measure.py <label> <executable> [--runs 5] [--idle 20] [-- app args]

For each run: start the executable, wait until a process of its tree has a
visible window at least 100x100, then until that window has been painted
(several colours, not one blank fill). After the last run, leave it idle and
add up the memory of the whole process tree. Needs psutil and Pillow, and
pyobjc-framework-Quartz on macOS. Runs on Windows and macOS.
"""

import json
import os
import re
import statistics
import subprocess
import sys
import time

import psutil
from PIL import ImageGrab

TIMEOUT = 60
MIN_SIDE = 100
MIN_COLOURS = 12


def windows_of(pids):
    """[(x, y, width, height)] of visible windows the processes own."""
    if sys.platform == "win32":
        import ctypes
        from ctypes import wintypes

        user32 = ctypes.windll.user32
        found = []

        @ctypes.WINFUNCTYPE(wintypes.BOOL, wintypes.HWND, wintypes.LPARAM)
        def each(hwnd, _):
            pid = wintypes.DWORD()
            user32.GetWindowThreadProcessId(hwnd, ctypes.byref(pid))
            if pid.value in pids and user32.IsWindowVisible(hwnd):
                rect = wintypes.RECT()
                user32.GetWindowRect(hwnd, ctypes.byref(rect))
                found.append((rect.left, rect.top, rect.right - rect.left, rect.bottom - rect.top))
            return True

        user32.EnumWindows(each, 0)
    else:
        import Quartz

        found = []
        for window in Quartz.CGWindowListCopyWindowInfo(
            Quartz.kCGWindowListOptionOnScreenOnly, Quartz.kCGNullWindowID
        ):
            if window["kCGWindowOwnerPID"] in pids and window.get("kCGWindowAlpha", 1) > 0:
                b = window["kCGWindowBounds"]
                found.append((int(b["X"]), int(b["Y"]), int(b["Width"]), int(b["Height"])))
    return [w for w in found if w[2] >= MIN_SIDE and w[3] >= MIN_SIDE]


def painted(window):
    x, y, width, height = window
    try:
        image = ImageGrab.grab(bbox=(x + 12, y + 12, x + width - 12, y + height - 12))
    except (OSError, subprocess.CalledProcessError):
        return False
    colours = image.convert("RGB").resize((160, 160)).getcolors(160 * 160) or []
    return len(colours) >= MIN_COLOURS


def tree(root):
    try:
        return [root, *root.children(recursive=True)]
    except psutil.NoSuchProcess:
        return []


def private_mb(process):
    """Private commit on Windows, physical footprint on macOS."""
    try:
        if sys.platform == "win32":
            return process.memory_info().private / 2**20
        text = subprocess.run(
            ["footprint", "-p", str(process.pid)], capture_output=True, text=True
        ).stdout
        found = re.search(r"phys_footprint: ([\d.]+) (KB|MB|GB)", text) or re.search(
            r"Footprint: ([\d.]+) (KB|MB|GB)", text
        )
        return float(found[1]) * {"KB": 1 / 1024, "MB": 1, "GB": 1024}[found[2]] if found else 0
    except psutil.Error:
        return 0


def stop(root):
    alive = tree(root)
    for process in alive:
        try:
            process.kill()
        except psutil.Error:
            pass
    psutil.wait_procs(alive, timeout=10)


def launch(command):
    started = time.perf_counter()
    root = psutil.Process(subprocess.Popen(command, cwd=os.path.dirname(command[0])).pid)
    shown = None
    while time.perf_counter() - started < TIMEOUT:
        windows = windows_of({p.pid for p in tree(root)})
        now = (time.perf_counter() - started) * 1000
        if windows and shown is None:
            shown = now
        if windows and any(painted(w) for w in windows):
            return root, shown, now
        time.sleep(0.01)
    return root, shown, None


def main():
    args = sys.argv[1:]
    extra = []
    if "--" in args:
        split = args.index("--")
        args, extra = args[:split], args[split + 1 :]
    label, executable = args[:2]
    option = lambda name, default: int(args[args.index(name) + 1]) if name in args else default
    runs, idle = option("--runs", 5), option("--idle", 20)

    command = [os.path.abspath(executable), *extra]
    shown, ready = [], []
    for run in range(runs):
        root, window_ms, painted_ms = launch(command)
        shown.append(window_ms and round(window_ms))
        ready.append(painted_ms and round(painted_ms))
        if run < runs - 1:
            stop(root)
            time.sleep(2)
    time.sleep(idle)
    processes = tree(root)
    memory = {f"{p.name()}:{p.pid}": round(private_mb(p), 1) for p in processes}
    before = sum(sum(p.cpu_times()[:2]) for p in processes)
    time.sleep(10)
    cpu = (sum(sum(p.cpu_times()[:2]) for p in tree(root)) - before) / 10 * 100
    resident = sum(p.memory_info().rss for p in tree(root)) / 2**20
    ImageGrab.grab().save(f"{label}.png")
    for x, y, width, height in windows_of({p.pid for p in processes})[:1]:
        ImageGrab.grab(bbox=(x, y, x + width, y + height)).save(f"{label}-window.png")
    stop(root)
    median = lambda values: statistics.median(v for v in values if v) if any(values) else None
    result = {
        "label": label,
        "window_ms": median(shown),
        "painted_ms": median(ready),
        "painted_runs_ms": ready,
        "processes": len(processes),
        "private_mb": round(sum(memory.values()), 1),
        "resident_mb": round(resident, 1),
        "idle_cpu_percent": round(cpu, 1),
        "memory_by_process": memory,
    }
    print("MEASURE", json.dumps(result))


main()
