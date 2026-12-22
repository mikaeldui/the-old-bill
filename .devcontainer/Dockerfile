FROM mcr.microsoft.com/devcontainers/rust:1-bookworm

USER root

RUN apt-get update \
    && apt-get install -y --no-install-recommends dbus-daemon libadwaita-1-dev libgtk-4-dev libwebkitgtk-6.0-dev pkg-config \
    && rm -rf /var/lib/apt/lists/*

COPY gpu-entrypoint.sh /usr/local/share/gpu-entrypoint.sh
ENTRYPOINT ["/bin/sh", "/usr/local/share/gpu-entrypoint.sh"]
CMD ["sleep", "infinity"]
