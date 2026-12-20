# Changelog

## Unreleased

- `pouletb serve` no longer runs out of file descriptors ("RPC accept failed: Too many open files") after peers keep asking for torrents it no longer has. librqbit leaves such sockets open until `listen.max_pending_handshakes` of them pile up; the default is now 32 instead of 256. A config file that sets 256 should be lowered too.
- librqbit 9.1.0, whose listener no longer dies when that limit is reached.

## 0.3.0

- `pouletb serve` keeps running and answers Transmission's RPC on `127.0.0.1:9091`, so Radarr and Sonarr can use pouletb as their download client: add torrents (`.torrent` data, magnet links, URLs), follow progress, set seed ratio and seed time, remove with or without the files. Torrents survive restarts. Configured under the new `serve` key (`listen`, `state_dir`, `seed_ratio`).
- With `share` off, `serve` stops each torrent once complete; with it on, at `serve.seed_ratio` or never, unless the client sets a goal for that torrent.
- With `bind_interface` set, `serve` exits when the VPN interface goes away or changes, so its service manager restarts it on the new one.
- The RPC is pouletb's own: rqbit's `http-api` is still never compiled in.

## 0.2.1

- Several pouletb can run at once again: when the DHT port saved from a previous run (or set in `dht.port`) is taken, a random one is used instead of failing with "error initializing persistent DHT: Address already in use".
- librqbit's features are explicit (`default-tls` only): rqbit's web UI / REST server (`http-api`) and DLNA server (`upnp-serve-adapter`) are never compiled in, and CI fails if either is enabled. The unused `http-api-client` is gone too.

## 0.2.0

- `--share` (or `"share": true`) keeps seeding after the download is verified, until Ctrl-C, showing upload speed, total uploaded, ratio and peers. `--share --overwrite` seeds an existing download.
- `--peer IP:PORT` connects to a known peer (repeatable).
- `bind_interface` accepts an address range such as `"10.128.0.0/10"`, binding to whichever interface holds an address in it and refusing to start when none does: a VPN kill switch that survives `utunN` renumbering.
- Completion and seeding summaries are printed even when the output is not a terminal.
- CI on Linux, macOS and Windows, with the strict clippy policy (all, pedantic and nursery denied).
- Homebrew: `brew install jfarcand/tap/pouletb`, which also installs the macOS companion's installer.
- Release binaries for macOS (Apple Silicon and Intel), Linux x86_64 and Windows x86_64, built by CI from the signed tag.

## 0.1.0

- First release: download a `.torrent` file, magnet link or URL with a progress bar, then exit.
- `--list`, `--only <regex>`, `--overwrite`, `-o`, `-v`/`-vv`, `--print-config`.
- JSON config exposing librqbit's options: rate limits, peer limit, listener with UPnP (on by default), DHT, trackers, peer timeouts, SOCKS5 proxy, bind interface, block/allow lists, peer id, client name.
- macOS companion app: `.torrent` files and magnet links open in Terminal.
