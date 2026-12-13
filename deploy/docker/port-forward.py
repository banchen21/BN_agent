"""把 Windows 局域网的端口转发到 Docker Desktop 只监听 127.0.0.1 的发布端口。

用法：python port-forward.py
"""

import socket
import threading
import time

LAN_TCP = {
    18080: 28080,
    18443: 28443,
    7443: 27443,
    7880: 27880,
    7881: 27881,
}

LAN_UDP = {port: port + 10000 for port in range(7882, 7893)}

IDLE_SECS = 120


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


def handle_tcp(client, target_port):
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


def tcp_listener(lan_port, target_port):
    srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    srv.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    srv.bind(("0.0.0.0", lan_port))
    srv.listen(64)
    print(f"tcp 0.0.0.0:{lan_port} -> 127.0.0.1:{target_port}", flush=True)
    while True:
        client, _ = srv.accept()
        threading.Thread(target=handle_tcp, args=(client, target_port), daemon=True).start()


class UdpClient:
    def __init__(self, lan_sock, client_addr, target_port):
        self.lan_sock = lan_sock
        self.client_addr = client_addr
        self.last = time.time()
        self.sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.sock.connect(("127.0.0.1", target_port))
        threading.Thread(target=self.reader, daemon=True).start()

    def reader(self):
        while True:
            try:
                data = self.sock.recv(65536)
            except OSError:
                return
            if not data:
                return
            self.last = time.time()
            try:
                self.lan_sock.sendto(data, self.client_addr)
            except OSError:
                return

    def send(self, data):
        self.last = time.time()
        try:
            self.sock.send(data)
        except OSError:
            pass


def udp_listener(lan_port, target_port):
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.bind(("0.0.0.0", lan_port))
    print(f"udp 0.0.0.0:{lan_port} -> 127.0.0.1:{target_port}", flush=True)
    clients = {}
    while True:
        data, addr = sock.recvfrom(65536)
        client = clients.get(addr)
        if client is None:
            client = UdpClient(sock, addr, target_port)
            clients[addr] = client
        client.send(data)
        now = time.time()
        if len(clients) > 32:
            for key in [k for k, v in clients.items() if now - v.last > IDLE_SECS]:
                clients.pop(key, None)


def main():
    for lan_port, target_port in LAN_TCP.items():
        threading.Thread(target=tcp_listener, args=(lan_port, target_port), daemon=True).start()
    for lan_port, target_port in LAN_UDP.items():
        threading.Thread(target=udp_listener, args=(lan_port, target_port), daemon=True).start()
    while True:
        time.sleep(3600)


if __name__ == "__main__":
    main()

