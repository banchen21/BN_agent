"""把本地一个 TCP 端口透明转发到另一个端口。

用法：python tcp-bridge.py <listen_port> <target_port> [bind_addr]
"""

import socket
import sys
import threading


def pipe(src, dst):
    try:
        while True:
            data = src.recv(65536)
            if not data:
                break
            dst.sendall(data)
    except OSError:
        pass
    finally:
        try:
            dst.shutdown(socket.SHUT_WR)
        except OSError:
            pass


def handle(client, target_port):
    try:
        server = socket.create_connection(("127.0.0.1", target_port), timeout=10)
        server.settimeout(None)
        threading.Thread(target=pipe, args=(client, server), daemon=True).start()
        pipe(server, client)
    except OSError:
        pass
    finally:
        try:
            client.close()
        except OSError:
            pass


def main():
    listen_port = int(sys.argv[1])
    target_port = int(sys.argv[2])
    bind_addr = sys.argv[3] if len(sys.argv) > 3 else "127.0.0.1"
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind((bind_addr, listen_port))
    srv.listen(64)
    print(f"tcp {bind_addr}:{listen_port} -> 127.0.0.1:{target_port}", flush=True)
    while True:
        client, _ = srv.accept()
        threading.Thread(target=handle, args=(client, target_port), daemon=True).start()


if __name__ == "__main__":
    main()
