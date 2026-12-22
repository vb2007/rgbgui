# The release build job's environment (ubuntu:22.04, its apt packages, stable Rust, cargo-about),
# for checking a package locally. See "Releases" in the README.
FROM ubuntu:22.04@sha256:f8094bc50f643efc04935a4bc01e4050c7e117cfaefc6653c8215aa876f7762f
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
    ca-certificates curl git build-essential pkg-config libfontconfig-dev && rm -rf /var/lib/apt/lists/*
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --component rustfmt,clippy
ENV PATH=/root/.cargo/bin:$PATH
RUN curl -sSfL https://github.com/EmbarkStudios/cargo-about/releases/download/0.9.3/cargo-about-0.9.3-x86_64-unknown-linux-musl.tar.gz \
    | tar xz --strip-components=1 -C /root/.cargo/bin cargo-about-0.9.3-x86_64-unknown-linux-musl/cargo-about
