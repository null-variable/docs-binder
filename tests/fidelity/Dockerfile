# Makes reference PDFs on computers without LibreOffice.
FROM debian:stable-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends libreoffice-writer-nogui \
    && rm -rf /var/lib/apt/lists/*
