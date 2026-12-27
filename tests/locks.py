"""Linux syscall checks for two PulsarFS mounts of the same volume."""
import errno
import fcntl
import os
import select
import signal
import struct
import subprocess
import sys
import time

EX = fcntl.LOCK_EX
SH = fcntl.LOCK_SH
UN = fcntl.LOCK_UN
NB = fcntl.LOCK_NB


def conflict(lock, file, mode, *args):
    try:
        lock(file, mode | NB, *args)
    except BlockingIOError:
        return
    raise AssertionError("incompatible lock granted")


def acquire(lock, file):
    # FUSE RELEASE can run asynchronously after the final close.
    deadline = time.monotonic() + 10
    while True:
        try:
            lock(file, EX | NB)
            return
        except BlockingIOError:
            if time.monotonic() >= deadline:
                raise
            time.sleep(0.05)


def holder(path, lock):
    with open(path, "r+b") as f:
        print("ready", flush=True)
        lock(f, EX)
        print("locked", flush=True)
        signal.pause()


def check(lock, a, b, replica):
    print("Checking", lock.__name__, flush=True)
    with open(a, "r+b") as x, open(b, "r+b") as y:
        lock(x, SH)
        lock(y, SH | NB)
        lock(y, UN)
        conflict(lock, y, EX)
        lock(x, EX)
        conflict(lock, y, SH)
        conflict(lock, y, EX)

        # Hold A through a transport failure. A restored connection must
        # still see the grant, even if the contender uses the same PID.
        os.rename(replica, replica + ".down")
        try:
            try:
                lock(y, EX | NB)
            except OSError as e:
                assert e.errno == errno.EIO, e
            else:
                raise AssertionError("granted during partition")
        finally:
            os.rename(replica + ".down", replica)
        conflict(lock, y, EX)
        lock(x, UN)
        lock(y, EX | NB)
        lock(y, UN)

        # A separate process on A dies without an explicit unlock.
        cmd = [sys.executable, "-S", __file__, "hold", a, lock.__name__]
        with subprocess.Popen(cmd, stdout=subprocess.PIPE, bufsize=0) as child:
            try:
                assert child.stdout.readline() == b"ready\n"
                assert child.stdout.readline() == b"locked\n"
                conflict(lock, y, EX)
            finally:
                child.kill()
        acquire(lock, y)
        lock(y, UN)

        # An interrupted blocking call must not leave a pending grant.
        lock(x, EX)
        for interrupt in (True, False):
            with subprocess.Popen(cmd[:-2] + [b, lock.__name__],
                                  stdout=subprocess.PIPE, bufsize=0) as child:
                try:
                    assert child.stdout.readline() == b"ready\n"
                    assert not select.select([child.stdout], [], [], 0.3)[0]
                    if interrupt:
                        child.kill()
                        child.wait(timeout=5)
                    else:
                        lock(x, UN)
                        assert child.stdout.readline() == b"locked\n"
                        conflict(lock, x, SH)
                finally:
                    child.kill()
        acquire(lock, x)
        dup = os.dup(x.fileno())
        x.close()
        if lock is fcntl.flock:
            conflict(lock, y, EX)
        else:
            acquire(lock, y)
        os.close(dup)
        acquire(lock, y)

    # A failed close has no caller left to retry it.
    with open(b, "r+b") as y:
        acquire(lock, y)
        lock(y, UN)
        x = open(a, "r+b")
        lock(x, EX)
        os.rename(replica, replica + ".down")
        try:
            try:
                x.close()
            except OSError as e:
                assert e.errno == errno.EIO, e
            time.sleep(0.2)
        finally:
            os.rename(replica + ".down", replica)
        acquire(lock, y)


def ranges(a, b):
    with open(a, "r+b") as x, open(b, "r+b") as y:
        fcntl.lockf(x, EX, 10, 5)
        fcntl.flock(y, EX | NB)  # Independent Linux lock families.
        fcntl.lockf(y, EX | NB, 5, 0)
        fcntl.lockf(y, EX | NB, 0, 15)
        conflict(fcntl.lockf, y, EX, 1, 14)
        fmt = "hhqqi4x"
        req = struct.pack(fmt, fcntl.F_WRLCK, os.SEEK_SET, 5, 10, 0)
        result = fcntl.fcntl(y, fcntl.F_GETLK, req)
        assert struct.unpack(fmt, result) == (fcntl.F_WRLCK, 0, 5, 10, os.getpid())
        fcntl.lockf(x, UN, 3, 7)
        fcntl.lockf(y, EX | NB, 3, 7)
        conflict(fcntl.lockf, y, SH, 1, 6)
        conflict(fcntl.lockf, y, SH, 1, 10)
        fcntl.lockf(x, UN)
        assert struct.unpack(fmt, fcntl.fcntl(y, fcntl.F_GETLK, req))[0] == fcntl.F_UNLCK


if __name__ == "__main__":
    if sys.argv[1] == "hold":
        holder(sys.argv[2], getattr(fcntl, sys.argv[3]))
    else:
        signal.alarm(90)
        a, b, replica = sys.argv[1:]
        for family in (fcntl.flock, fcntl.lockf):
            check(family, a, b, replica)
        ranges(a, b)
        print("PulsarFS lock tests passed")
