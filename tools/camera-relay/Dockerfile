FROM debian:trixie-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ffmpeg python3 \
    && rm -rf /var/lib/apt/lists/*
COPY relay.py /opt/camera-relay/relay.py
ENTRYPOINT ["python3", "/opt/camera-relay/relay.py"]
