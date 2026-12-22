# Types Korean into the app through real input methods on Linux.
# Needs a Linux build of the app and a document whose first paragraph starts with "1. ":
#   docker build -t ime - < tests/ime/Dockerfile
#   docker run --rm -v "$PWD/tests/ime:/ime:ro" -v "$APP:/app:ro" -v "$DOCX:/a.docx:ro" \
#     ime dbus-run-session -- bash /ime/check.sh x11-ibus    # or x11-fcitx5, wayland-fcitx5
FROM ubuntu:24.04
RUN apt-get update \
    && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
        ca-certificates curl build-essential pkg-config python3 dbus dbus-x11 \
        libfontconfig-dev libwayland-dev libxkbcommon-x11-dev libx11-xcb-dev \
        fonts-nanum fonts-liberation fonts-dejavu-core mesa-vulkan-drivers \
        libglib2.0-bin dconf-gsettings-backend \
        xvfb xdotool openbox ibus ibus-hangul fcitx5 fcitx5-hangul sway wtype \
    && rm -rf /var/lib/apt/lists/*
