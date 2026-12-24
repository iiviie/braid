# Images for the simulated machines in lab.py.
FROM rust:1-alpine AS build
RUN apk add --no-cache musl-dev
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src src
RUN --mount=type=cache,target=/usr/local/cargo/registry --mount=type=cache,target=/src/target \
    cargo build --release --locked --jobs 4 && cp target/release/braid /braid

FROM alpine:3 AS machine
RUN apk add --no-cache ca-certificates
COPY --from=build /braid /usr/local/bin/braid
CMD ["braid", "--no-open", "--dir", "/files", "--data", "/state"]

# A web server whose internet lines can be slowed down.
FROM nginx:alpine AS origin
RUN apk add --no-cache iproute2-tc iproute2-minimal
