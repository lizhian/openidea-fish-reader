# Fish Reader (摸鱼阅读)

A discreet local `.txt` novel reader plugin for [OpenIDEA](https://openidea.sh/).

## What It Does

- **Two display modes**:
  - **Status bar** (default): renders the current snippet in the native bottom status bar with independent left/right blank click zones (`reader-1-prev`, `reader-2-content`, `reader-3-next`, `reader-4-progress`).
  - **Floating bar**: transparent, borderless, non-focus-stealing overlay that can be dragged and snapped to any of OpenIDEA's 9 window anchors, with configurable font color and opacity.
- **Quick disguise (Welcome Mode)**: double-click the novel text (or run `Toggle Welcome Text`) to switch instantly to customizable disguise text (default: `Compiling...`).
- **Recent books & progress**: persists reading progress per book and lists the 3 most recently opened books in the progress (`%`) popup menu for one-click switching.
- **Navigation & search**: modal dialog for chapter browsing (built-in Chinese/English chapter heuristics or custom regex) and full-text search.
- **Encoding detection**: automatically detects UTF-8, UTF-16 LE/BE (with or without BOM), GB18030/GBK, and Big5, with manual override in settings.
- **Shortcuts**: `Ctrl+Alt+Right` (Next Page) and `Ctrl+Alt+Left` (Previous Page), customizable in OpenIDEA `Settings › Keymap › Fish Reader`.

## Capabilities & Privacy

Fish Reader runs strictly locally inside OpenIDEA's WebAssembly sandbox and requests **no network, process, or write-outside-plugin-dir capabilities**.

| Capability | Kind | Risk | Why It Is Needed |
| --- | --- | --- | --- |
| `fs.read:~/` | Optional | High | Lets the `Choose Local TXT File` command read local `.txt` files you explicitly select under your home directory (`~/`) without copying them. Only the user-selected `.txt` file is read (up to 16 MiB). **If you deny or revoke this capability**, the plugin still works by importing a `.txt` file through the Fish Reader dialog into the plugin's own private directory. |
| `storage` | Required | Low | Persists reading offset per book, the 3-book recent history, active book source, display preferences, and Welcome Mode state. |
| `events` | Required | Low | Listens to `settings-changed` so edits in OpenIDEA Settings immediately refresh the active book and reading area. |

## Build from Source

Requires Rust with the `wasm32-wasip2` target and the `openidea-plugin` CLI:

```sh
rustup target add wasm32-wasip2
cargo test
openidea-plugin build
openidea-plugin check .
```

To package a signed `.oiplugin` archive:

```sh
openidea-plugin pack . --key /path/to/lizhian.key --publisher lizhian
openidea-plugin check lizhian.fish-reader-0.1.0.oiplugin
```

## License

[MIT](LICENSE)
