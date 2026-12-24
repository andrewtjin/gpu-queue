import os
import subprocess
import sys
import time

START = os.environ.get("GPU_QUEUE_START")
locks = []


def hold(name="busy"):
    file = open(name, "a")
    if sys.platform == "win32":
        import msvcrt
        msvcrt.locking(file.fileno(), msvcrt.LK_NBLCK, 1)
    else:
        import fcntl
        fcntl.flock(file, fcntl.LOCK_EX | fcntl.LOCK_NB)
    locks.append(file)


def add(name, line):
    with open(name, "a") as file:
        file.write(f"{line}\n")


def count_up(name="count"):
    n = 0
    while True:
        n += 1
        with open(name, "w") as file:
            file.write(f"{START} {n}")
        time.sleep(0.05)


def wait_for(name):
    while not os.path.exists(name):
        time.sleep(0.02)


def child(script, **options):
    return subprocess.Popen([sys.executable, "-c", f"from job import *; {script}"], **options)
