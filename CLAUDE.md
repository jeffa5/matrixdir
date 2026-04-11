# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Commands

```sh
cargo build          # build workspace
cargo run            # run the matrixdir demo binary
cargo test           # run tests (none yet)
cargo clippy         # lint
rustfmt              # format
```

The dev environment is managed with Nix. Run `nix develop` or use direnv (`direnv allow`) to get a shell with all dependencies (openssl, sqlite, protobuf, clippy, rustfmt, cargo-insta).

To run only one crate's binary:

```sh
cargo run -p mdsync-matrix -- <homeserver> <username>
```

`mdsync-signal` lives in its own Cargo workspace (separate from the top-level one) due to a native `sqlite3` link conflict between `presage-store-sqlite` and `matrix-sdk-sqlite`. Build and run it with:

```sh
cargo build --manifest-path crates/mdsync-signal/Cargo.toml
cargo run   --manifest-path crates/mdsync-signal/Cargo.toml -- [OPTIONS]

# First run: prints QR code — scan with Signal app to link as secondary device
cargo run --manifest-path crates/mdsync-signal/Cargo.toml -- --path ./signal-archive --db ./signal.db3

# Export all stored history, then exit
cargo run --manifest-path crates/mdsync-signal/Cargo.toml -- --path ./signal-archive --db ./signal.db3 --history

# Subsequent runs reconnect automatically and receive live messages
```

## Architecture

### Workspace crates

- **`crates/matrixdir`** — core library implementing the file storage format, plus a small demo binary (`main.rs`) that exercises read/write/watch.
- **`crates/mdsync-matrix`** — CLI binary that logs into a Matrix homeserver and syncs all room events to a matrixdir on disk.

### Core data model (`crates/matrixdir`)

The library uses a **typestate pattern** with phantom type parameters to enforce read vs. write access at compile time:

- `read_write.rs` — zero-sized marker types `Read` and `Write`, plus the `ReaderWriter` trait they both implement.
- `MatrixDir<RW>` (`matrixdir.rs`) — root directory handle; holds a `BTreeMap<String, MatrixRoomDir<RW>>` and (for writers) a `LockFile`.
- `MatrixRoomDir<RW>` (`matrixroomdir.rs`) — per-room directory; holds a `BTreeMap<u128, MatrixFile<RW>>` keyed by the file's start timestamp.
- `MatrixFile<RW>` (`matrixfile.rs`) — individual `.jsonl` file; opened in append mode for writes, `BufReader` for reads.
- `MatrixDirWatcher<H>` (`watcher.rs`) — wraps the `notify` crate; routes `Create`/`Modify` FS events to a `MatrixEventHandler`.
- `LockFile` (`lockfile.rs`) — PID lockfile using `create_new`; removed on `Drop`.

### On-disk format

```
<root>/
  lock.pid
  <room-name>/
    <timestamp_millis>-events.jsonl   # append-only JSONL, one Matrix event per line
    attachments/
      <server-name>/<media-id>        # not yet implemented
```

Files are named by the millisecond timestamp of their first event. The writer always appends to the latest existing file. Readers iterate files in timestamp order, line by line. The `follow: bool` flag on iterators keeps them open at EOF for use with the watcher.

### mdsync-matrix

Connects to a Matrix homeserver via `matrix-sdk`, registers async handlers for `AnySyncTimelineEvent`, extracts room name and server timestamp, and calls `MatrixDir::write_event`. Handles SAS emoji device verification interactively.

### mdsync-signal

Links to Signal as a secondary device (like Signal Desktop) via `presage` + `presage-store-sqlite`. On first run, displays a QR code to scan; subsequent runs reconnect automatically using the stored registration in the SQLite database.

Receives `Content` events from a presage `receive_messages()` stream and writes them to matrixdir in **Matrix event format** (`m.room.message`, `m.reaction`) so the same reader tooling works across both Matrix and Signal archives. Room names are hex-encoded group master keys for groups, or sender UUIDs for 1:1 conversations.

`--history` mode iterates all contacts and groups in the presage store and bulk-exports their full message history to matrixdir, then exits.

Lives in its own Cargo workspace (`crates/mdsync-signal/Cargo.toml`) due to a native `sqlite3` link conflict between presage and matrix-sdk.
