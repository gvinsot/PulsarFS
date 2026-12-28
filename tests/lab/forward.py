"""Exercise the actual -L and -R arguments of a generated service locally."""
import os
import signal
import socket
import sys
import threading


def pump(reader, writer):
    try:
        while data := reader.recv(65536):
            writer.sendall(data)
    except OSError:
        pass
    try:
        writer.shutdown(socket.SHUT_WR)
    except OSError:
        pass


def connect(listener, path):
    while True:
        reader, _ = listener.accept()
        writer = socket.socket(socket.AF_UNIX)
        try:
            writer.connect(path)
        except OSError:
            reader.close()
            writer.close()
            continue
        threading.Thread(target=pump, args=(reader, writer)).start()
        threading.Thread(target=pump, args=(writer, reader)).start()


for index, arg in enumerate(sys.argv):
    if arg in ("-L", "-R"):
        source, target = sys.argv[index + 1].split(":")
        listener = socket.socket(socket.AF_UNIX)
        if os.path.exists(source):
            os.unlink(source)
        listener.bind(source)
        listener.listen()
        threading.Thread(target=connect, args=(listener, target), daemon=True).start()

signal.pause()
