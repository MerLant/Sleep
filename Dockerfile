# Server only; the desktop client is built natively on each platform.
FROM rust:1-slim-trixie AS build
RUN apt-get update && apt-get install -y --no-install-recommends cmake clang make && rm -rf /var/lib/apt/lists/*
WORKDIR /src
COPY . .
RUN cargo build --release --locked -p sleep-server

FROM debian:trixie-slim
RUN useradd --system --create-home --home-dir /var/lib/sleep sleep
COPY --from=build /src/target/release/sleep-server /usr/local/bin/
USER sleep
WORKDIR /var/lib/sleep
RUN mkdir data
VOLUME /var/lib/sleep/data
EXPOSE 8080/tcp 8081/udp 8081/tcp
CMD ["sleep-server", "/etc/sleep/server.toml"]
