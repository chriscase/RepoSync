#!/usr/bin/env python3
"""A Git long-running filter process that returns every file unchanged.

Configured as `filter.lfs.process`, it plays a Git LFS installation that is
broken in the worst way: Git believes the LFS filter ran, and the file is
stored whole. The protocol is the one in gitattributes(5), "Long Running
Filter Process".
"""

import sys

stdin = sys.stdin.buffer
stdout = sys.stdout.buffer


def read_packet():
    header = stdin.read(4)
    if len(header) < 4:
        sys.exit(0)
    length = int(header, 16)
    if length == 0:
        return None
    return stdin.read(length - 4)


def read_until_flush():
    packets = []
    while True:
        packet = read_packet()
        if packet is None:
            return packets
        packets.append(packet)


def write_packet(payload: bytes):
    stdout.write(b"%04x" % (len(payload) + 4) + payload)


def flush():
    stdout.write(b"0000")
    stdout.flush()


def main():
    read_until_flush()  # git-filter-client, version=2
    write_packet(b"git-filter-server\n")
    write_packet(b"version=2\n")
    flush()
    read_until_flush()  # capabilities
    write_packet(b"capability=clean\n")
    write_packet(b"capability=smudge\n")
    flush()
    while True:
        read_until_flush()  # command=..., pathname=...
        content = b"".join(read_until_flush())
        write_packet(b"status=success\n")
        flush()
        for start in range(0, len(content), 65516):
            write_packet(content[start : start + 65516])
        flush()
        flush()


if __name__ == "__main__":
    main()
