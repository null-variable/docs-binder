# Makes reference PDFs with one fixed LibreOffice, because other versions lay out text differently.
# On ARM computers, build and run it with `--platform linux/amd64`.
FROM ubuntu:24.04
ARG VERSION=26.8.3.1
ARG SHA256=e7cd3538e85818ff9dd9bb65386769fde927011242aace5a144989f4000dcabf
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates curl fontconfig fonts-liberation fonts-nanum \
        libcairo2 libcups2t64 libdbus-1-3 libglib2.0-0t64 libnss3 libsm6 libx11-xcb1 \
        libxext6 libxinerama1 libxrandr2 libxrender1 \
    && rm -rf /var/lib/apt/lists/*
RUN cd /tmp \
    && curl -fsSL --retry 3 -o office.tgz "https://downloadarchive.documentfoundation.org/libreoffice/old/$VERSION/deb/x86_64/LibreOffice_${VERSION}_Linux_x86-64_deb.tar.gz" \
    && echo "$SHA256  office.tgz" | sha256sum -c - \
    && tar -xzf office.tgz \
    && dpkg -i LibreOffice_*/DEBS/*.deb \
    && ln -s /opt/libreoffice*/program/soffice /usr/local/bin/soffice \
    && rm -rf office.tgz LibreOffice_*
WORKDIR /work
CMD ["sh", "-c", "soffice --headless --convert-to pdf *.docx"]
