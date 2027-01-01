# Portal

Portal runs Linux containers on a Mac, each in its own small VM, using
Apple's Virtualization.framework. It answers the Docker API itself, so
`docker`, `docker compose` and other tools that use that API work unchanged.
A Compose stack shares one VM, so a stack of ten costs about what one
container does. Kubernetes runs as k3s inside a Portal container, and a
small SwiftUI app shows what is running, who started it (including coding
agents), and what each stack uses.

> **Status: early.** Portal works day to day on Apple Silicon, but it is
> young: expect rough edges, and report them.

## Requirements

- An Apple Silicon Mac, macOS 14 or later
- To build: Rust (stable) with the `aarch64-unknown-linux-musl` target, and
  Xcode for the app

## Build from source

```sh
rustup target add aarch64-unknown-linux-musl
cargo build --release
codesign --force --sign - --entitlements portal.entitlements target/release/portal
sh scripts/mk-app.sh          # target/Portal.app, with the portal command inside
```

The VMs boot an Alpine Linux kernel with Portal's agent as their init.
`scripts/mk-guest-assets.sh` builds and installs it from Alpine's
`linux-virt` and `busybox-static` packages, which it expects in
`assets/apk/` (see the script for the versions).

## Use

```sh
target/release/portal docker up --activate    # start Portal; make it the current Docker context
docker run --rm alpine echo hello
docker compose up -d
target/release/portal docker down
```

`portal --help` lists the rest: sandboxes, images, port forwarding, and an
MCP server for coding agents.

## Docs

- [Architecture](docs/ARCHITECTURE.md): the processes, the VMs, and how a
  request becomes a running container

## Tests

```sh
cargo test -p portal -p portal-proto
sh scripts/smoke-vm-docker.sh     # end to end; needs a Mac that can start VMs
scripts/bench-docker.py           # how long starts, stops and requests take
```

The smoke suites run in a Portal home of their own (`~/.portal-test`), so
they leave your containers alone.

## Contributing

Issues and pull requests are welcome; the templates ask for what helps. CI
checks formatting and lint, builds and unit-tests every pull request on
macOS; please run the smoke suites that cover your change before asking for
review.

Formatting (rustfmt, swift-format) and lint (clippy, Swift compiler
warnings) are enforced: any warning fails CI. Run `sh scripts/lint.sh` to
check as CI does, or `sh scripts/lint.sh --fix` to format and apply
clippy's fixes.

Report security problems privately (see [SECURITY.md](SECURITY.md)).

## License

[MIT](LICENSE)
