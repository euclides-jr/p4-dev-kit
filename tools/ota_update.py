#!/usr/bin/env python3
"""Export an ESP application image and upload it to the idle P4 panel over LAN."""
import argparse
import hashlib
import os
from pathlib import Path
import socket
import subprocess
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
# Application slot size in partitions.csv (TARGET in src/ota.rs).
MAX_IMAGE_BYTES = 0x540000


def read_response(stream):
    line = stream.readline(1024)
    fields = line.decode("ascii").strip().split(" ", 2)
    if len(fields) < 2 or fields[0] != "HTTP/1.1":
        raise RuntimeError("Invalid HTTP response from panel")
    headers = {}
    for _ in range(32):
        line = stream.readline(1024)
        if line == b"\r\n":
            return int(fields[1]), headers
        if not line.endswith(b"\r\n"):
            break
        name, value = line.decode("ascii").strip().split(":", 1)
        headers[name.lower()] = value.strip()
    raise RuntimeError("Incomplete HTTP response from panel")


def upload(host, port, image, token):
    if not 288 <= len(image) <= MAX_IMAGE_BYTES:
        raise ValueError(f"Application must fit a {MAX_IMAGE_BYTES:,}-byte OTA slot")
    if len(token) < 32 or not token.isascii() or any(c.isspace() for c in token):
        raise ValueError("OTA_TOKEN must contain at least 32 ASCII characters without whitespace")
    digest = hashlib.sha256(image).hexdigest()
    header = (
        "POST /firmware HTTP/1.1\r\n"
        f"Host: {host}:{port}\r\n"
        f"Authorization: Bearer {token}\r\n"
        f"Content-Length: {len(image)}\r\n"
        f"X-SHA256: {digest}\r\n"
        "Content-Type: application/octet-stream\r\n"
        "Expect: 100-continue\r\nConnection: close\r\n\r\n"
    ).encode("ascii")
    with socket.create_connection((host, port), timeout=15) as connection:
        connection.settimeout(120)
        with connection.makefile("rb") as stream:
            connection.sendall(header)
            status, headers = read_response(stream)
            if status != 100:
                hint = {409: "stop playback and calls first", 401: "check OTA_TOKEN"}.get(status, "check board logs")
                raise RuntimeError(f"Panel rejected upload (HTTP {status}); {hint}")
            for offset in range(0, len(image), 16384):
                connection.sendall(image[offset:offset + 16384])
            status, headers = read_response(stream)
            body = stream.read(min(int(headers.get("content-length", "0")), 1024))
            if status != 200:
                raise RuntimeError(f"OTA failed (HTTP {status}): {body.decode(errors='replace').strip()}")
    return digest


def token_from_config():
    if token := os.environ.get("OTA_TOKEN"):
        return token
    config = ROOT / ".cargo/esp-config.local.toml"
    if config.is_file():
        with config.open("rb") as stream:
            if token := tomllib.load(stream).get("env", {}).get("OTA_TOKEN"):
                return token
    raise ValueError("Set OTA_TOKEN in the environment or .cargo/esp-config.local.toml")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("host", help="Board Wi-Fi IPv4 address")
    parser.add_argument("--port", type=int, default=8080)
    parser.add_argument("--elf", type=Path, default=ROOT / "target/riscv32imafc-unknown-none-elf/debug/p4-dev-kit")
    parser.add_argument("--image", type=Path, help="Use an already-exported raw application .bin")
    args = parser.parse_args()
    try:
        token = token_from_config()
        with tempfile.TemporaryDirectory(prefix="p4-dev-kit-ota-") as temporary:
            binary = args.image or Path(temporary) / "firmware.bin"
            if args.image is None:
                subprocess.run([
                    "espflash", "save-image", "--chip", "esp32p4",
                    "--flash-size", "16mb", str(args.elf), str(binary),
                ], cwd=ROOT, check=True)
            image = binary.read_bytes()
            print(f"Uploading {len(image):,} bytes to {args.host}:{args.port}; playback must be paused.")
            digest = upload(args.host, args.port, image, token)
            print(f"Verified and activated; panel is rebooting. SHA-256: {digest}")
    except (OSError, ValueError, RuntimeError, subprocess.CalledProcessError) as error:
        parser.exit(1, f"OTA: {error}\n")


if __name__ == "__main__":
    main()
