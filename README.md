# amo-telegram

Rust Telegram bot providing a persistent Bash PTY over Telegram through a SOCKS5 proxy.

## Terminal UI

The bot creates one Telegram message for each terminal session and updates that message with `editMessageText` instead of sending a new message for every command. Authorized users’ incoming command messages are deleted on a best-effort basis after their text is captured, keeping the chat clean. This requires the bot to be able to delete messages in the chat; deletion failures are logged and do not block command execution. Output is displayed in a monospace `<pre>` block and the inline control keyboard remains attached to the terminal message.

This version is a transcript-style terminal UI. It strips ANSI escape sequences for readable command output, but it is **not yet a full VT100 screen emulator**; full-screen applications such as `htop`, `vim`, and `nano` will not render faithfully.

## Build on Raspberry Pi

```bash
sudo apt update
sudo apt install -y build-essential pkg-config libssl-dev unzip
# Install/update Rust stable with rustup if required.
cd /opt/amo/amo-telegram
cargo build --release
sudo install -Dm755 target/release/amo-telegram /opt/amo/bin/amo-telegram
```

Configure `/opt/amo/amo-telegram/.env`:

```dotenv
BOT_TOKEN=YOUR_TELEGRAM_BOT_TOKEN
SOCKS5_PROXY=socks5h://127.0.0.1:1080
ALLOWED_USER_IDS=123456789
RUST_LOG=info
```

Protect the file and start the service:

```bash
sudo chmod 600 /opt/amo/amo-telegram/.env
sudo install -Dm644 systemd/amo-telegram.service /etc/systemd/system/amo-telegram.service
sudo systemctl daemon-reload
sudo systemctl enable --now amo-telegram
sudo journalctl -u amo-telegram -f
```

## Commands

`/start`, `/terminal`, `/new`, `/status`, `/cancel`, `/clear`, `/exit`.

The PTY session persists between messages. Inline buttons send control bytes (Ctrl-C, Ctrl-D, Ctrl-Z, Ctrl-L, Ctrl-A, Ctrl-E, Ctrl-U, Ctrl-K, Tab, Esc, and arrow keys).

## Notes

- One active command is accepted per user session.
- Default command timeout is 30 seconds; maximum configurable timeout is 120 seconds using `/timeout N` as a command prefix is not currently implemented as a separate Telegram command; timeout defaults remain 30 seconds.
- Only configured Telegram user IDs are allowed.
- The bot token must remain private.
