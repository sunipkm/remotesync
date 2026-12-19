"""Hands records and files to the local RemoteSync daemon, which streams
them to another device. The Python counterpart of the `remotesync-stream`
crate, using only the standard library (Python 3.9 or later).

    from remotesync_stream import Stream

    gps = Stream.records("lab-nas", "gps", format="jsonl", every="hour")
    gps.record(b'{"lat": 42.6, "lon": -71.3}')
    gps.flush()

    cam = Stream.files("lab-nas", "camera", every="day")
    cam.file("night/img_0042.fits", fits_bytes)

On Linux, files are handed over as memory-backed files (memfd), without
copying them between the processes.
"""

import json
import os
import socket
import struct
import sys

try:
    import fcntl
except ImportError:  # Windows
    fcntl = None

MAX_FRAME = 64 << 10
PROTOCOL = 1  # the local protocol's version (remotesync_stream::proto::PROTOCOL)
RECORD_MAX = 64 << 20
INLINE_MAX = 64 << 20
# Linux: no more changes of the seals, the size or the data (fcntl has these
# names from Python 3.8 only where the C library does).
F_ADD_SEALS = 1033
SEALS = 0x1 | 0x2 | 0x4 | 0x8


def socket_path():
    """$REMOTESYNC_STREAM_SOCKET, or stream.sock in RemoteSync's home."""
    path = os.environ.get("REMOTESYNC_STREAM_SOCKET")
    if path:
        return path
    home = os.environ.get("REMOTESYNC_HOME")
    if not home:
        if sys.platform == "darwin":
            home = os.path.expanduser("~/Library/Application Support/remotesync")
        else:
            config = os.environ.get("XDG_CONFIG_HOME") or os.path.expanduser("~/.config")
            home = os.path.join(config, "remotesync")
    return os.path.join(home, "stream.sock")


class StreamError(Exception):
    pass


class Stream:
    """One open stream: one connection to the daemon."""

    def __init__(self, open_msg, path=None):
        self._sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self._sock.connect(path or socket_path())
        self._send({"t": "open", **open_msg})
        reply = self._reply()
        if reply.get("t") != "opened":
            self._sock.close()
            raise StreamError(reply.get("why", "refused"))
        # The memory budget the daemon granted: {"bytes": N} and/or {"items": N}.
        self.memory = reply.get("memory", {})

    @classmethod
    def records(cls, device, name, format="jsonl", every="hour", pack=False,
                header=None, memory_bytes=64 << 20, durable=True, gps_clock=False, path=None):
        """A stream of records. `format`: jsonl, raw or binary. `every`:
        "hour", "day", "each", ("records", N) or ("bytes", N)."""
        boundary = {"records": every[1]} if isinstance(every, tuple) and every[0] == "records" else \
            {"bytes": every[1]} if isinstance(every, tuple) else every
        content = {"kind": "records", "format": format, "boundary": boundary, "pack": pack}
        if header:
            content["header"] = header
        return cls(cls._open(device, name, content, memory_bytes, durable, gps_clock), path)

    @classmethod
    def files(cls, device, name, every="none", memory_bytes=64 << 20, durable=True,
              gps_clock=False, path=None):
        """A stream of whole files, grouped in folders every "day", "hour",
        or "none"."""
        content = {"kind": "files", "every": every}
        return cls(cls._open(device, name, content, memory_bytes, durable, gps_clock), path)

    @staticmethod
    def _open(device, name, content, memory_bytes, durable, gps_clock):
        return {"protocol": PROTOCOL, "device": device, "name": name, "content": content,
                "memory": {"bytes": memory_bytes}, "durable": durable, "gps_clock": gps_clock}

    def _send(self, msg, data=b"", fd=None):
        body = json.dumps(msg).encode()
        head = struct.pack(">I", len(body)) + body
        if fd is not None:
            sent = socket.send_fds(self._sock, [head], [fd])
            head = head[sent:]
        self._sock.sendall(head + data)

    def _read(self, n):
        out = b""
        while len(out) < n:
            chunk = self._sock.recv(n - len(out))
            if not chunk:
                raise StreamError("the daemon closed the connection")
            out += chunk
        return out

    def _reply(self):
        (n,) = struct.unpack(">I", self._read(4))
        if n > MAX_FRAME:
            raise StreamError("oversized reply")
        return json.loads(self._read(n))

    def record(self, data, time_ms=None):
        """Hands over a record (bytes); timed by the daemon unless
        `time_ms` (Unix milliseconds, UTC) is given."""
        if len(data) > RECORD_MAX:
            raise StreamError(f"a record of {len(data)} bytes")
        msg = {"t": "record", "len": len(data)}
        if time_ms is not None:
            msg["time_ms"] = int(time_ms)
        self._send(msg, data)

    def file(self, path, data, time_ms=None):
        """Hands over a whole file, `path` relative to the stream."""
        msg = {"t": "file", "path": path, "len": len(data)}
        if time_ms is not None:
            msg["time_ms"] = int(time_ms)
        if hasattr(os, "memfd_create"):
            fd = os.memfd_create(path.replace("/", "_"), os.MFD_CLOEXEC | os.MFD_ALLOW_SEALING)
            try:
                view = memoryview(data)
                while view:
                    view = view[os.write(fd, view):]
                os.lseek(fd, 0, os.SEEK_SET)
                # Nobody changes it any more: the daemon sends it from this
                # memory.
                fcntl.fcntl(fd, F_ADD_SEALS, SEALS)
                msg["fd"] = True
                self._send(msg, fd=fd)
            finally:
                os.close(fd)
        else:
            if len(data) > INLINE_MAX:
                raise StreamError(f"{path}: too large to hand over without memfd")
            self._send(msg, data)

    def flush(self):
        """Waits until the daemon holds everything handed over so far."""
        self._send({"t": "flush"})
        reply = self._reply()
        if reply.get("t") != "flushed":
            raise StreamError(reply.get("why", "failed"))

    def close(self):
        self._sock.close()

    def __enter__(self):
        return self

    def __exit__(self, *exc):
        self.close()
