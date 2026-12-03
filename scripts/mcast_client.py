#!/usr/bin/env python3
import argparse, json, socket, struct, sys, time, urllib.request


def ifindex(name):
    return socket.if_nametoindex(name)


def recv_v4(args):
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind(("0.0.0.0", args.port))
    if args.group:
        mreq = socket.inet_aton(args.group) + socket.inet_aton(args.iface_addr)
        sock.setsockopt(socket.IPPROTO_IP, socket.IP_ADD_MEMBERSHIP, mreq)
    data = []
    deadline = time.time() + args.timeout
    while len(data) < args.count and time.time() < deadline:
        sock.settimeout(max(0.1, deadline - time.time()))
        try:
            packet, _ = sock.recvfrom(4096)
        except socket.timeout:
            break
        data.append(packet)
    with open(args.out, "w", encoding="utf-8") as handle:
        for packet in data:
            handle.write(packet.decode("utf-8", "replace") + "\n")
    print(len(data))


def send_v4(args):
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind((args.src, 0))
    if args.group:
        sock.setsockopt(
            socket.IPPROTO_IP, socket.IP_MULTICAST_IF, socket.inet_aton(args.src)
        )
        sock.setsockopt(socket.IPPROTO_IP, socket.IP_MULTICAST_TTL, 1)
    for index in range(args.count):
        sock.sendto(f"{args.tag}-{index}".encode(), (args.dst, args.port))


def recv_v6(args):
    sock = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    sock.bind(("::", args.port))
    group = socket.inet_pton(socket.AF_INET6, args.group)
    mreq = group + struct.pack("=I", ifindex(args.iface))
    sock.setsockopt(socket.IPPROTO_IPV6, socket.IPV6_JOIN_GROUP, mreq)
    data = []
    deadline = time.time() + args.timeout
    while len(data) < args.count and time.time() < deadline:
        sock.settimeout(max(0.1, deadline - time.time()))
        try:
            packet, _ = sock.recvfrom(4096)
        except socket.timeout:
            break
        data.append(packet)
    with open(args.out, "w", encoding="utf-8") as handle:
        for packet in data:
            handle.write(packet.decode("utf-8", "replace") + "\n")
    print(len(data))


def send_v6(args):
    index = ifindex(args.iface)
    sock = socket.socket(socket.AF_INET6, socket.SOCK_DGRAM)
    sock.bind((args.src, 0, 0, index))
    for n in range(args.count):
        sock.sendto(
            f"{args.tag}-{n}".encode(),
            (args.dst, args.port, 0, index),
        )


def status(args):
    with urllib.request.urlopen(
        f"http://127.0.0.1:{args.port}/v1/status", timeout=3
    ) as response:
        value = json.load(response)
    if args.counter:
        print(value.get("stats", {}).get(args.counter, 0))
    elif args.remote:
        print(json.dumps(value.get("multicast", {}), sort_keys=True))
    else:
        print(json.dumps(value, sort_keys=True))


def policy(args):
    body = {
        "acl": {
            "default_action": "allow",
            "rules": [
                {
                    "name": "deny-mcast",
                    "action": "deny",
                    "direction": "outbound",
                    "dst": "224.0.0.0/4",
                }
            ],
        },
        "qos": {"enabled": False, "classes": []},
    }
    request = urllib.request.Request(
        f"http://127.0.0.1:{args.port}/v1/policy",
        data=json.dumps(body).encode(),
        method="PUT",
        headers={"content-type": "application/json"},
    )
    with urllib.request.urlopen(request, timeout=3) as response:
        print(response.status)


parser = argparse.ArgumentParser()
sub = parser.add_subparsers(dest="command", required=True)

p = sub.add_parser("recv-v4")
p.add_argument("iface")
p.add_argument("iface_addr")
p.add_argument("port", type=int)
p.add_argument("count", type=int)
p.add_argument("timeout", type=float)
p.add_argument("out")
p.add_argument("--group")
p.set_defaults(fn=recv_v4)

p = sub.add_parser("send-v4")
p.add_argument("src")
p.add_argument("dst")
p.add_argument("port", type=int)
p.add_argument("count", type=int)
p.add_argument("tag")
p.add_argument("--group", action="store_true")
p.set_defaults(fn=send_v4)

p = sub.add_parser("recv-v6")
p.add_argument("iface")
p.add_argument("group")
p.add_argument("port", type=int)
p.add_argument("count", type=int)
p.add_argument("timeout", type=float)
p.add_argument("out")
p.set_defaults(fn=recv_v6)

p = sub.add_parser("send-v6")
p.add_argument("iface")
p.add_argument("src")
p.add_argument("dst")
p.add_argument("port", type=int)
p.add_argument("count", type=int)
p.add_argument("tag")
p.set_defaults(fn=send_v6)

p = sub.add_parser("status")
p.add_argument("port", type=int)
p.add_argument("--counter")
p.add_argument("--remote", action="store_true")
p.set_defaults(fn=status)

p = sub.add_parser("deny-mcast")
p.add_argument("port", type=int)
p.set_defaults(fn=policy)

args = parser.parse_args()
args.fn(args)
