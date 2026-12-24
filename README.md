# Klip

Raycast-style cross-platform clipboard manager (macOS + Windows) with local SQLite FTS5 search, CLI access, and end-to-end encrypted (E2EE) Cloudflare R2 sync.

## Architecture

- `crates/klip-core`: Storage (`SQLite` + `FTS5`), image blob/thumbnail management, `Argon2id` + `XChaCha20-Poly1305` E2EE envelope, Cloudflare R2 / S3 sync via `rusty-s3`, and privacy marker filtering.
- `crates/klip-cli`: Terminal CLI (`klip list`, `klip search`, `klip copy`, `klip sync`, `klip update`).
- `apps/desktop`: Tauri v2 + SolidJS Split-Pane floating panel (`NSPanel` on macOS for fullscreen overlay + non-activating focus; `GetForegroundWindow` + `SendInput` auto-paste on Windows; signed auto-updates via GitHub Releases).

## History and sync

- On first launch after upgrading, Klip rebuilds the search index and counts from local history in a single SQLite transaction. Large histories may take longer to open once. Upgrade the desktop app and CLI together. Both use the same database.
- Changing a search or filter clears the previous selection. Background refreshes keep the selected clip when it still appears in the loaded results. Search waits for IME composition to finish.
- Klip skips capture when it cannot read clipboard formats. Auto-paste checks the original target before sending the keystroke. If focus restoration fails, the item may already be on the clipboard.
- With sync enabled, local edits and their outgoing events commit together. Klip retains pending images through cleanup and confirms all images in a batch are available remotely before sending its events. A failed image upload leaves the batch queued for retry.

### Incremental R2 sync (v2)

- Klip publishes an encrypted, immutable sequence of batches per device, plus a small encrypted committed head. Images remain content-addressed and independently encrypted; batches are published only after their required images are present.
- A device discovers other devices through the head prefix and downloads only committed batches after its own durable SQLite cursor. Head discovery does not list the growing event history. An interrupted upload reuses its durable reserved batch; an interrupted download does not advance the cursor until the batch has been applied.
- CLI and desktop use an OS advisory lock beside the shared database, so they cannot publish concurrent batches from the same local store. R2 conditional writes protect the stream head from competing publishers.
- Upgrade all devices and the CLI together. The v2 client imports the existing encrypted v1 event history and periodically reconciles legacy events during transition; an old client cannot read v2 batches. No bucket objects are automatically deleted or rewritten by migration. Keep the same R2 endpoint, bucket, prefix and E2EE key. Do not use an old client to overwrite or roll back the new protocol.
- The initial catch-up (and periodic legacy reconciliation) can still scan the legacy history. After that, ordinary incremental cycles scale with the number of device heads and new batches, not the accumulated v2 history. Legacy reconciliation is not a substitute for upgrading other devices.


## Default Shortcuts

- **macOS global toggle**: `Control+Space`
- **Windows global toggle**: `Alt+\`` (`Alt+Backquote`)
- **Sequential paste**: `Command+Shift+V` (macOS) / `Control+Shift+V` (Windows, configurable in Settings). Each press pastes the next item in the current list order (top to bottom) into the active app and advances a cursor; it does not reorder the list. Copying something new resets the cursor. A normal paste still refreshes the item's use time and floats it to the top.
- **In-panel**:
  - `Enter`: Paste to previously active window (configurable to copy-only in Settings)
  - `Cmd/Ctrl+Enter`: Copy without pasting (or paste when `paste_on_enter` is off)
  - `Cmd/Ctrl+Shift+P`: Pin / Unpin
  - `Cmd/Ctrl+Backspace`: Delete item
  - `Cmd/Ctrl+K`: Action menu
  - `Cmd/Ctrl+,`: Settings (paste behavior, retention by count/days/both, hotkey, ignored apps, R2 sync)
  - `Esc`: Close popover or hide panel

## Commands

```bash
# Install CLI to ~/.local/bin/klip
just install-cli

# Configure paste & retention limits (count | days | both | unlimited)
klip config --paste-on-enter true --retention both --max-items 10000 --max-days 90

# Configure Cloudflare R2 E2EE sync (prompts for R2 Secret + E2EE Passphrase; default interval: 300s / 5 min)
klip sync setup \
  --endpoint https://<account-id>.r2.cloudflarestorage.com \
  --bucket clip-sync \
  --access-key-id <ACCESS_KEY_ID>

# Check for or install CLI updates from GitHub Releases
klip update --check
klip update

# Run desktop app in dev/local mode
just dev-desktop

# Build desktop app bundle
just build-desktop

# Cross-check Windows target from macOS
just check-win

# Exercise history queries and captures on synthetic 10k and 50k databases
cargo test --release -p klip-core --test history_perf -- --ignored --nocapture

# Run panel query and selection tests
cd apps/desktop && bun test
```
