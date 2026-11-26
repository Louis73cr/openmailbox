# Toolchain for the native desktop app (GTK 4, libadwaita, WebKitGTK 6). Ubuntu 24.04's libraries
# and glibc are the oldest the package supports, so the binary runs on 24.04 and later.
FROM ubuntu:24.04
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl build-essential pkg-config \
      libgtk-4-dev libadwaita-1-dev libwebkitgtk-6.0-dev \
    && rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --component clippy --default-toolchain 1.99.1 \
    && cargo install cargo-deb --locked && chmod -R a+rwX /usr/local/cargo /usr/local/rustup
