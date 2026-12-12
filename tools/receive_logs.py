#!/usr/bin/env python3
"""Receive P4 dev kit UDP logs; no third-party packages required."""
import argparse
import datetime
import socket


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=5514)
    parser.add_argument("--output", help="Append received records to this file")
    args = parser.parse_args()
    sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    sock.bind(("0.0.0.0", args.port))
    output = open(args.output, "a", buffering=1) if args.output else None
    print(f"Listening on UDP {args.port}", flush=True)
    try:
        while True:
            data, sender = sock.recvfrom(4096)
            now = datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="milliseconds")
            line = f"{now} {sender[0]} {data.decode('utf-8', errors='replace')}"
            print(line, flush=True)
            if output:
                output.write(line + "\n")
    except KeyboardInterrupt:
        pass
    finally:
        sock.close()
        if output:
            output.close()


if __name__ == "__main__":
    main()
