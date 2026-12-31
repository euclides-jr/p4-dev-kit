#!/usr/bin/env python3
"""Serve the latest RTSP frame in the P4 display's pixel format and orientation."""

import hmac
import os
import subprocess
import threading
import time
import zlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import quote, urlsplit, urlunsplit

FRAME_BYTES = 480 * 270 * 2
MAX_ACCESS_UNIT = 256 * 1024
IDLE_SECONDS = 5
FRAME_MAX_AGE = 2


def camera_url(source, credentials):
    settings = dict(line.split("=", 1) for line in credentials.splitlines() if "=" in line)
    username, password = settings.get("username"), settings.get("password")
    url = urlsplit(source)
    if not username or not password or url.scheme not in {"rtsp", "rtsps"} or not url.netloc or url.username:
        raise ValueError("Set the RTSP source URL and provide username and password in the credentials file")
    auth = f"{quote(username, safe='')}:{quote(password, safe='')}"
    return urlunsplit(url._replace(netloc=f"{auth}@{url.netloc}"))


def ffmpeg_command(source):
    return [
        "ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error",
        "-rtsp_transport", "tcp", "-timeout", "5000000", "-threads", "2", "-i", source,
        "-map", "0:v:0", "-an", "-sn", "-dn",
        "-vf", ("fps=3,scale=480:270:force_original_aspect_ratio=decrease:force_divisible_by=2,"
                "pad=480:270:(ow-iw)/2:(oh-ih)/2,setsar=1,transpose=clock"),
        "-pix_fmt", "rgb565le", "-threads", "2", "-f", "rawvideo", "pipe:1",
    ]


def h264_command(source):
    return [
        "ffmpeg", "-nostdin", "-hide_banner", "-loglevel", "error",
        "-rtsp_transport", "tcp", "-timeout", "5000000", "-threads", "2", "-i", source,
        "-map", "0:v:0", "-an", "-sn", "-dn",
        "-vf", ("fps=10,scale=640:360:force_original_aspect_ratio=decrease:force_divisible_by=2,"
                "pad=640:360:(ow-iw)/2:(oh-ih)/2,pad=640:368:0:4,setsar=1,format=yuv420p"),
        "-c:v", "libx264", "-threads", "1", "-preset", "ultrafast", "-tune", "zerolatency",
        "-profile:v", "baseline", "-b:v", "500k", "-maxrate", "700k", "-bufsize", "350k",
        "-x264-params", "keyint=10:min-keyint=10:scenecut=0:ref=1:aud=1:repeat-headers=1:force-cfr=1",
        "-flush_packets", "1", "-f", "h264", "pipe:1",
    ]


def access_units(stream):
    # x264 starts each access unit with an AUD. The H.264 escape mechanism
    # prevents the start-code byte sequence from appearing inside NAL data.
    delimiter = b"\x00\x00\x01\x09"
    buffer = bytearray()
    for data in iter(lambda: stream.read1(8192), b""):
        buffer.extend(data)
        first = buffer.find(delimiter)
        while first >= 0:
            next_unit = buffer.find(delimiter, first + len(delimiter))
            if next_unit < 0:
                del buffer[:first]
                break
            if next_unit - first > MAX_ACCESS_UNIT:
                return
            boundary = next_unit - (buffer[next_unit - 1] == 0)
            yield bytes(buffer[first:boundary])
            del buffer[:next_unit]
            first = 0
        if len(buffer) > MAX_ACCESS_UNIT:
            return


def stop_capture(process):
    process.terminate()
    try:
        process.wait(timeout=2)
    except subprocess.TimeoutExpired:
        process.kill()


class Camera:
    def __init__(self, source):
        self.source = source
        self.condition = threading.Condition()
        self.last_request = float("-inf")
        self.latest = None
        threading.Thread(target=self.capture, daemon=True).start()

    def frame(self):
        with self.condition:
            self.last_request = time.monotonic()
            self.condition.notify()
            if self.latest and self.last_request - self.latest[0] <= FRAME_MAX_AGE:
                return self.latest[1]
        return None

    def active(self):
        return time.monotonic() - self.last_request < IDLE_SECONDS

    def capture(self):
        while True:
            with self.condition:
                self.condition.wait_for(self.active)
            # FFmpeg can include the authenticated source URL in error messages.
            with subprocess.Popen(ffmpeg_command(self.source), stdout=subprocess.PIPE,
                                  stderr=subprocess.DEVNULL) as process:
                try:
                    while len(frame := process.stdout.read(FRAME_BYTES)) == FRAME_BYTES:
                        frame = zlib.compress(frame, level=1)
                        with self.condition:
                            if not self.active():
                                break
                            self.latest = (time.monotonic(), frame)
                    else:
                        print("Camera stopped delivering frames", flush=True)
                finally:
                    stop_capture(process)
                    with self.condition:
                        self.latest = None
            time.sleep(1)


def handler_for(camera, h264_source, token):
    expected_auth = f"Bearer {token}".encode("ascii")
    h264_viewer = threading.Lock()

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            if not hmac.compare_digest(self.headers.get("Authorization", "").encode("latin1"), expected_auth):
                self.send_frame(401)
            elif self.path == "/stream.h264":
                self.stream_h264()
            elif self.path != "/frame.rgb565.zlib":
                self.send_frame(404)
            else:
                frame = camera.frame()
                if frame is None:
                    self.send_frame(503)
                else:
                    self.send_frame(200, frame)

        def stream_h264(self):
            if not h264_viewer.acquire(blocking=False):
                self.send_frame(503)
                return
            try:
                self.connection.settimeout(4)
                self.send_response(200)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Cache-Control", "no-store")
                self.end_headers()
                with subprocess.Popen(h264_command(h264_source), stdout=subprocess.PIPE,
                                      stderr=subprocess.DEVNULL) as process:
                    try:
                        for packet in access_units(process.stdout):
                            self.wfile.write(len(packet).to_bytes(4, "big"))
                            self.wfile.write(packet)
                    finally:
                        stop_capture(process)
            except (ConnectionError, TimeoutError):
                pass
            finally:
                h264_viewer.release()

        def send_frame(self, status, frame=b""):
            self.send_response(status)
            self.send_header("Cache-Control", "no-store")
            self.send_header("Content-Length", str(len(frame)))
            if frame:
                self.send_header("Content-Type", "application/octet-stream")
            self.end_headers()
            if frame:
                self.wfile.write(frame)

        def log_message(self, _format, *_args):
            pass

    return Handler


def main():
    source = os.environ.get("CAMERA_RTSP_URL", "rtsp://192.168.178.65:554/stream1")
    h264_source = os.environ.get("CAMERA_H264_RTSP_URL", source)
    credentials = Path("/run/secrets/camera-credentials").read_text()
    token = Path("/run/secrets/camera-relay-token").read_text().strip()
    if not token:
        raise SystemExit("The camera relay token is empty")
    camera = Camera(camera_url(source, credentials))
    with ThreadingHTTPServer(("0.0.0.0", 8101), handler_for(camera, camera_url(h264_source, credentials), token)) as server:
        server.serve_forever()


if __name__ == "__main__":
    main()
