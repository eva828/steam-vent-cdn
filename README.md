# SteamVentCdn

Download Steam Workshop items via Steam CDN.

This project is a high-level application built on top of the
[steam-vent](https://codeberg.org/steam-vent/steam-vent) library.

## Installation

```bash
cargo install --git https://github.com/eva828/SteamVentCdn.git
```

## Usage

```bash
# Basic download
steam-vent-cdn <APP_ID> <ITEM_ID>

# Download with authentication
# (password is prompted securely; avoid passing it on the command line)
steam-vent-cdn --username <user> <APP_ID> <ITEM_ID>

# Credentials can also be provided via environment variables
# (CLI arguments take precedence; without a username the tool connects anonymously)
STEAM_USERNAME=<user> STEAM_PASSWORD=<pass> steam-vent-cdn <APP_ID> <ITEM_ID>

# Specify output directory
steam-vent-cdn -o ./output <APP_ID> <ITEM_ID>

# List available versions
steam-vent-cdn --list-versions <APP_ID> <ITEM_ID>

# Increase parallel downloads
steam-vent-cdn --parallel-download 32 <APP_ID> <ITEM_ID>
```

## Proxy

When the network can only reach the internet through an HTTP proxy, the CM connection is
established through that proxy as well:

```bash
HTTPS_PROXY=http://proxy.example:3128 steam-vent-cdn <APP_ID> <ITEM_ID>
```

The proxy is resolved in this order:

1. `Config::builder().proxy(...)` (explicit configuration)
2. `HTTPS_PROXY`, `https_proxy`, `ALL_PROXY`, `all_proxy` (the first non-empty value wins)
3. no proxy: a direct connection

`http://` and `https://` proxies are supported. A value without a scheme (`host:port`) is treated
as `http://`, and when the port is omitted it defaults to `8080` for `http` and `443` for `https`.
`socks5://` and other schemes are rejected with an error. With an `http://` proxy the `CONNECT`
request (including `Proxy-Authorization`) leaves in cleartext, so use `https://` when the path to
the proxy is not trusted.

```rust
let proxy = "http://proxy.example:3128".parse()?;
let config = Config::builder().app_id(app_id).proxy(proxy).build();
```

Through a proxy only CM servers on port 443 are tried, and a proxy that requires authentication
fails with `HTTP 407`. There is no fallback to a direct connection, so a broken proxy is never
silently masked. `NO_PROXY` is not evaluated: unset the environment variable to connect directly.

## Status

Implemented:

- Workshop item download
- Anonymous and authenticated sessions, including `STEAM_USERNAME` / `STEAM_PASSWORD`
- Steam CM connection through an HTTP proxy (`HTTPS_PROXY` / `ALL_PROXY` / `ConfigBuilder::proxy`)

In progress (branch `feat/app-download`):

- App depot download with platform filtering (`--os`)
- Per-depot manifest override (`--manifest DEPOT_ID:MANIFEST_ID`)
- Steam client compatible layout with generated ACF files (`--layout steam`)
- Shared depot handling (`--shared-depots skip|auto`)

## Notes

This project was developed with the help of AI.

## License

MIT
