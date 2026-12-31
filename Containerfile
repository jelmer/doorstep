FROM docker.io/library/rust:1-trixie AS build
WORKDIR /src
COPY . .
RUN cargo build --release --locked

FROM docker.io/library/debian:trixie-slim
RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates tini tzdata && \
    rm -rf /var/lib/apt/lists/* && \
    useradd --uid 1000 --create-home doorstep && \
    install -d -o doorstep -g doorstep /var/lib/doorstep
COPY --from=build /src/target/release/doorstep /usr/local/bin/doorstep
ENV XDG_CONFIG_HOME=/etc XDG_STATE_HOME=/var/lib
USER doorstep
VOLUME /var/lib/doorstep
# Only SIGINT triggers a clean shutdown.
STOPSIGNAL SIGINT
ENTRYPOINT ["tini", "--", "doorstep"]
EXPOSE 8080
CMD ["--listen", "0.0.0.0:8080"]
