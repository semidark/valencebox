#!/usr/bin/env python3
import os
import pty
import select
import struct
import sys
import termios
import fcntl
import errno

VPORT_PATH = '/dev/virtio-ports/pty'
# Wire sanity cap, mirroring the host side of this same frame protocol
# (oracle sandbox/src/core/pty-channel.ts `MAX_FRAME_SIZE = 16 MiB`): frames
# are length-prefixed (>IB), so an attacker or a host bug can claim any
# length up to 2^32-1 and make the daemon accumulate forever. Reject the
# frame on its header before buffering its payload, and tear the session
# down the same way the host side does on an oversized frame (error + close;
# pty-daemon.service Restart=always re-spawns).
MAX_FRAME_PAYLOAD = 16 * 1024 * 1024

def open_port():
    try:
        return os.open(VPORT_PATH, os.O_RDWR)
    except Exception as e:
        sys.stderr.write(f"pty-daemon: failed to open {VPORT_PATH}: {e}\n")
        sys.exit(1)

def write_all(fd, buf):
    """os.write may write fewer bytes than requested; loop until done."""
    view = memoryview(buf)
    while view:
        n = os.write(fd, view)
        if n <= 0:
            raise OSError("pty-daemon: zero-length write")
        view = view[n:]

def main():
    port_fd = open_port()

    pid, master_fd = pty.fork()
    if pid == 0:
        os.environ['TERM'] = 'xterm-256color'
        os.environ['HOME'] = '/root'
        # systemd gives the daemon no locale; TUI apps need UTF-8
        os.environ['LANG'] = 'C.UTF-8'
        try:
            os.execlp('/bin/bash', 'bash', '--login')
        except Exception as e:
            sys.stderr.write(f"pty-daemon: failed to exec bash: {e}\n")
            sys.exit(1)

    port_buf = bytearray()

    try:
        while True:
            r, _, _ = select.select([port_fd, master_fd], [], [])

            if port_fd in r:
                chunk = os.read(port_fd, 4096)
                if not chunk:
                    break
                port_buf.extend(chunk)

                while len(port_buf) >= 5:
                    payload_len, msg_type = struct.unpack('>IB', port_buf[:5])
                    if payload_len > MAX_FRAME_PAYLOAD:
                        sys.stderr.write(
                            f"pty-daemon: frame payload too large ({payload_len} bytes, "
                            f"cap {MAX_FRAME_PAYLOAD}) — closing session\n")
                        return
                    frame_len = 5 + payload_len
                    if len(port_buf) < frame_len:
                        break
                    payload = port_buf[5:frame_len]
                    del port_buf[:frame_len]

                    if msg_type == 1:
                        write_all(master_fd, payload)
                    elif msg_type == 2:
                        if len(payload) == 4:
                            cols, rows = struct.unpack('>HH', payload)
                            ws = struct.pack('HHHH', rows, cols, 0, 0)
                            fcntl.ioctl(master_fd, termios.TIOCSWINSZ, ws)
                    elif msg_type == 3:
                        try:
                            os.kill(pid, 15)
                        except:
                            pass
                        return

            if master_fd in r:
                try:
                    data = os.read(master_fd, 4096)
                    if not data:
                        break
                except OSError as e:
                    if e.errno == errno.EIO:
                        break
                    raise

                header = struct.pack('>IB', len(data), 1)
                write_all(port_fd, header + data)

    finally:
        try:
            os.close(master_fd)
        except:
            pass
        try:
            os.close(port_fd)
        except:
            pass

if __name__ == '__main__':
    main()
