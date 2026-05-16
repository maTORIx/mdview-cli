# mdview

Preview Markdown files in your browser, from any terminal.

```
$ mdview README.md
▸ Open: https://mdview.fdbm.dev/#r=AbCdEf123456&t=...
```

The CLI opens a **WebRTC DataChannel directly to your browser**. File contents
stream peer-to-peer and never touch any server. A tiny signaling service at
`mdview.fdbm.dev` only relays the initial SDP/ICE exchange.

## Install

You'll need a recent Rust toolchain (1.80+).

```sh
cargo install --git https://github.com/matorix/mdview-cli.git mdview
```

…or clone and build:

```sh
git clone https://github.com/matorix/mdview-cli.git
cd mdview-cli
cargo build --release
install -m755 target/release/mdview ~/.local/bin/mdview
```

## Update

```sh
cargo install --git https://github.com/matorix/mdview-cli.git mdview --force
```

`--force` is required so `cargo install` overwrites the existing binary. If you
built from a local clone instead, `git pull && cargo build --release` and
re-install the produced binary.

## Usage

```sh
mdview README.md
```

The first browser that opens the printed URL claims the one-time token in the
URL fragment. Subsequent viewers are rejected.

Options:

```
--no-open               Just print the URL.
--signal <URL>          Override the signaling endpoint
                        (default: https://mdview.fdbm.dev)
--timeout <SEC>         Give up if no viewer connects (default: 300)
--watch                 Watch served files and live-reload the viewer
                        when they change on disk.
-v, -vv, -vvv           Verbose / debug / trace logging.
```

### Live reload (`--watch`)

With `--watch`, the CLI watches every file the viewer is allowed to fetch
(the entry Markdown and anything it references) and pushes a notification
over the WebRTC data channel when one of them changes. The viewer
re-renders the current document automatically. File-system events are
debounced (~150 ms) so editor save patterns (rename+swap, truncate+write)
collapse into a single reload.

## How file access works

`mdview` never serves arbitrary files. The Markdown you pass on the command
line is the entry point; from there, only files **referenced** by that
Markdown (images, linked `.md` files, etc.) become serveable. Navigation to a
linked `.md` recursively expands the allow-list to that file's references.
Path traversal (`..`), symlinks, absolute paths, and URL-encoded variants are
all canonicalized and matched against the allow-list — anything outside it
returns a uniform 403 so the browser cannot probe file existence.

## License

MIT. See [LICENSE](./LICENSE).
