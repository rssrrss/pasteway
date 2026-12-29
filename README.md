# pasteway

Share the clipboard between a Linux (Wayland) desktop and an Android phone.
One static Rust binary. Needs `wl-clipboard` and `cliphist` at run time.

![Demo: the laptop on the left, the phone page on the right](docs/demo.gif)

The demo is recorded from the real daemon and page with sample entries and stand-in
clipboard tools (`python3 demo/make_demo.py`, after a release build).

- The daemon serves a small web page over HTTPS on your Tailscale address.
- The page lists your `cliphist` history (the same list `clipmenu` shows). Each
  row has a copy icon and a remove icon; tap the text to show the full entry.
  Removing an entry deletes it from `cliphist` on the desktop too.
- Linux to phone: each new text copy reaches the open page and is copied to the
  phone clipboard. Pull fetches the list again and copies the newest item.
- Phone to Linux: Send, or Paste & send. Android blocks background clipboard
  reads, so this direction is always a tap.

## Build and set up

    cargo build --release
    target/release/pasteway init     # token + self-signed cert in ~/.config/pasteway
    target/release/pasteway serve
    target/release/pasteway url      # open this on the phone once to pair

Chrome needs HTTPS to use the Clipboard API and to install the page as an app.

- **Tailscale certificate (preferred).** Enable HTTPS certificates for the tailnet
  in the Tailscale admin console (DNS, HTTPS Certificates), run
  `sudo tailscale set --operator=$USER` once, then `pasteway init`. It fetches a
  real certificate for the machine's MagicDNS name, which Chrome trusts with
  nothing to install. `pasteway url` then prints that name, and `serve` renews
  the certificate at start.
- **Self-signed fallback.** Without Tailscale HTTPS, `init` makes a self-signed
  certificate. Install `~/.config/pasteway/cert.pem` on the phone (Settings,
  Security, Install a certificate, CA certificate).

The page can be installed from Chrome's menu and then appears in Android's Share
menu: shared text fills the box, and a tap on Send text puts it on the laptop.

`systemd/pasteway.service` is a user unit that expects the binary at
`~/.local/bin/pasteway`. It needs the Wayland environment, so start it from your
compositor, for example
`systemctl --user import-environment WAYLAND_DISPLAY XDG_RUNTIME_DIR; systemctl --user start pasteway`.

`pasteway pause`, `resume` and `toggle` switch auto-push off and on.

**Files to the phone:** `pasteway send FILE...` queues files, or copy files in the file
manager and run `pasteway send` with no arguments. They appear under "Files from
laptop" on the phone page at once, with a download button and a remove button. Files
wait in `$XDG_RUNTIME_DIR/pasteway-outbox` (memory-backed, mode 600, gone at logout),
up to 100 MiB each, 300 MiB in total, and expire after 24 hours.

**Media to the laptop:** a POST to `/send` with an `image/*`, `video/*`, `audio/*` or
`application/pdf` content type goes to the clipboard as that type (up to 20 MiB).
Anything else is treated as text.

`tools/http_shortcuts_export.py` writes an import file for the HTTP Shortcuts app
(Android) so its Share menu can send text to the laptop. The file holds the token,
so it is written outside the repository with mode 600.

Environment: `PASTEWAY_BIND` (address to bind, default `tailscale ip -4`),
`PASTEWAY_PORT` (default 8443).

## Security

- Every request except the static page needs `Authorization: Bearer <token>`,
  compared in constant time. The token travels in the URL fragment when pairing.
- Binds to one address only, never all interfaces.
- Clipboard text is never logged and the daemon writes nothing to disk. The
  history shown on the phone is whatever `cliphist` has stored, including copies
  from a password manager, so anyone with the token can read it.
- Auto-push skips copies flagged `x-kde-passwordManagerHint`, non-text and
  items over 1 MiB.
- Token, cert and key live in `~/.config/pasteway` (mode 600) and are gitignored.
