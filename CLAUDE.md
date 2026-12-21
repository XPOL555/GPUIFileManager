# FileManager

A lightweight Windows file manager in Rust. The goal is File Pilot-level speed with bounded, predictable memory use. The UI uses **taut 0.9**, an immediate-mode toolkit, hosted in the app's own Win32 windows (`Win32Presenter`).

## Commands
- `cargo run -- <path>`: start in `<path>` (default: user profile)
- `cargo test`: unit tests (sorting, formatting, path completion, drop rules, file names, settings, taut views). Some run the real shell in `%TEMP%`: copy / move / rename, a file sent to the Recycle Bin and restored, Explorer's menus read (`FM_DUMP_MENU=1` prints them)
- `cargo build --release`: LTO build without a console window
- `cargo build --release --features portable`: the portable build (settings next to the exe)
- `pwsh bench/run.ps1`: benchmark (fixtures in `%TEMP%\fm-bench`, release build, FileManager and the other installed file managers) into `bench/results.json`; see `bench/README.md`
- `cargo run --manifest-path tools/icon/Cargo.toml`: regenerate `assets/app.ico` and `assets/icon.png` from `assets/icon.svg` (standalone crate, not part of the app build)

## Layout
- `src/main.rs`: bootstrap (COM, start path) then `taut_ui::run`
- `src/taut_host.rs`: Win32 host for taut `Ui`s. Owns the frameless HWNDs (DWM rounded corners/dark mode, `WM_NCCALCSIZE`, `WM_NCHITTEST` with `HTMAXBUTTON` Snap Layouts), `Win32Presenter`, unclipped pop-out `WS_POPUP` context menu windows, drop targets, folder-watch messages, COPYDATA tab messages (protocol 3, `TabCargo`), native menu and file-drag loops, and event-driven push wakeups. Property `FileManager.Window` marks the app's windows
- `src/taut_ui/`: modular browser UI (`mod.rs` state/worker/actions/tests, `chrome.rs` titlebar/tabs/sidebar/address bar, `views.rs` details/tree/list/grids/preview/Cover Flow/status bar, `overlays.rs` Win11 context menus/settings/About/dialogs/snackbar)
- `src/assets.rs`: Lucide SVG `IconBank` (cached `taut::Drawing` handles) and full-color vector app logo
- `src/taut_flow.rs`: Cover Flow rasterized on the CPU into a picture (thin vertical strips, bottom-40% reflections, icon margin trimming, opaque occlusion, viewport-edge fade, vertical gradient). Face-on covers still use 2px strips. Strips are counted, never added up: float sums may stop moving and hang the app
- `src/view_mode.rs`: `ViewMode` (details, tree, list, M/L/XL icons, Cover Flow)
- `src/bench.rs`: opt-in JSON logger when `FM_BENCH` is set. `FM_BENCH_STEPS` drives open / view / scroll / wait / mem / quit from the taut host after each paint
- `src/icons.rs`: native icons and thumbnails: requests from views, LIFO job queues, worker threads, coalesced wakeups, O(1) byte-budgeted LRU caches of `Arc<Bitmap>` with monotonic eviction log for multi-window cleanup
- `src/shell_images.rs`: Win32 side of icons/thumbnails (system image list, `IShellItemImageFactory`), writing straight-alpha `0xAARRGGBB` pixels directly into `Arc<[u32]>` via a per-thread reusable GDI `HDC`
- `src/settings.rs`: `Settings` store, JSON in `%APPDATA%\FileManager\settings.json`, or `settings.json` next to the exe in the portable build (feature `portable`; `%APPDATA%` again when its folder can't be written; `Location`, chosen once, shown in About); `Settings::apply` saves in the background
- `src/theme.rs`: `ThemeChoice` (dark, dimmed, light) and the dimmed theme's `Accent`
- `src/i18n.rs`: UI strings (English, Italian). The language lives in `Settings`; `set_language` switches it live
- `src/file_ops.rs`: copy / move / delete / rename through `IFileOperation`, each on a thread of its own (the shell's progress, conflict and confirmation dialogs; `taut_ui::run` doesn't return while one runs); files on the clipboard (`CF_HDROP` + `Preferred DropEffect`, as Explorer); `CutFiles` global (faded until pasted). Its tests really copy, move and rename in `%TEMP%` through the shell
- `src/dnd.rs`: file drag and drop: the drag source (the shell's data object, `SHDoDragDrop`), each window's drop target, drop zones recorded while describing, Explorer's copy / move rules (`drop_kind`), the text under the drag image
- `src/hooks.rs`: channel of `HookEvent`s from drop targets and folder watches; `wake` so the host drains them during OLE's drag loop
- `src/folder_sizes.rs`: folder sizes on demand (`Settings::folder_sizes`): one walk per subfolder of the listed folder on 2 worker threads, LIFO, cancelled through the listing's `Cancel` when it is left, skipping reparse points and `Settings::size_exclusions`, reporting a running count; a bounded cache of results (fresh for 5 minutes, F5 walks again)
- `src/fs.rs`: `list()` (`NtQueryDirectoryFile` with reusable 256 KB buffer and `FindFirstFileExW` fallback, no recursion), compact `Entry` (inline 24-byte `SmallName`, shared `Arc<PathBuf>` dir, interned extensions, boxed rare metadata, raw NTFS `modified_ticks`), `FolderSize` and `Entry::size_label` ("1.2 GB…" while walking, "≥" when something was skipped), the Recycle Bin's path (`RECYCLE_BIN`, a shell parsing name that tabs hold like a folder), photos / videos and `MediaFilter`, ASCII-fast natural sort + parallel merge sort, path completion, size and date formatting
- `src/shell.rs`: Win32/COM (drives, known folders, `ShellExecuteW`, native `IContextMenu`, shortcut targets, properties, window placement, dark native menus)
- `src/shell_menu.rs`: Explorer's context menu read entry by entry (labels, verbs, icons, submenus) on a thread of its own that keeps it until the app's menu closes and invokes the entry picked there; icons and entries that come late are sent after
- `src/recycle.rs`: the Recycle Bin read from the disk (`X:\$Recycle.Bin\<SID>\$I…` / `$R…`), empty / full state, emptying
- `installer/`: `filemanager.wxs` (WiX 5 MSI), `filemanager.nsi` (NSIS setup), both per-machine; `build.ps1` builds them into `dist/` (`-Format msi|nsis|all`, `-SkipBuild`). The MSI `UpgradeCode` must never change
- `web-docs/`: public docs site (Nuxt 4 + Docus, bun); the Performance page is hidden in `web-docs/drafts/` until the benchmark is run again; benchmark data in `web-docs/data/bench.json` (the harness's `bench/results.json`). Deployed to GitHub Pages by `.github/workflows/docs.yml` on pushes to `main` touching `web-docs/**`. See `web-docs/README.md`
- `build.rs` + `assets/app.rc`: embed `assets/app.ico` as icon resource 1 (Explorer shows it; the taut host loads it for every window)

## Rules
- **Memory must stay bounded.** No recursive watchers and no index of the disk. Folder sizes (`folder_sizes`) are only computed on demand for the subfolders of the listed folder, cancelled when it is left, with default exclusions (`Intermediate`, `DerivedDataCache`, `.git`, `node_modules`), and nothing per file is kept: just one number per folder in a capped cache. This is the whole reason this project exists: File Pilot grows to GBs on UE projects. The tree view keeps only expanded folders; icon and thumbnail caches have byte budgets.
- Do not guess taut's API. Check the sources in `~/.cargo/registry/src/*/taut-0.9.*` before assuming a signature. `ui.rows` opens a column that must be closed. `El::align(along, across)`: first arg is along the flow, second is across. Trial tests panic if describe changes the window on a second idle run: do not poll icons or use `Instant::now()` inside describe; use `ui.animate` / taut's clock.
- `Bitmap` stores straight-alpha `0xAARRGGBB` `Arc<[u32]>` directly and is shared with taut via `ui.add_shared_picture`. Evicted pictures must be dropped with `ui.drop_picture`.
- `shell::show_context_menu` runs a nested Win32 modal loop. The host shows it after `describe`, never while describing.
- Explorer's entries come from `shell_menu`: its thread owns the `IContextMenu`, so commands are invoked there (`ShellMenu::invoke`), never on the UI thread. The first menu a process builds lacks the packaged apps' entries (Terminal, VS Code…): `taut_ui::run` warms one up in the background at startup.
- Menu item bitmaps (`HBITMAP`) are 32-bit handles sign-extended: they may look negative. Only -1 (`HBMMENU_CALLBACK`, drawn through `WM_MEASUREITEM`/`WM_DRAWITEM`) and 1 to 11 are special.
- The file drag loop (`dnd::drag_files`) starts from the host loop, where the drop targets of the app's own windows can still get their `HookEvent`s delivered.
- Win32 hooks (drop target, watch messages) never touch taut: they only `hooks::send` events, which the host drains with `hooks::poll`.
- A drop never answers `DROPEFFECT_MOVE`: the app moves the files itself (Explorer's "optimized move"), so it answers `DROPEFFECT_NONE` and the source must not delete anything.
- `SendMessageTimeoutW` to another instance uses `SMTO_BLOCK`, so nothing re-enters this thread meanwhile.
- A drop zone is recorded with `dnd::record`; zones are cleared at the start of every describe, and the innermost (highest priority) zone under the cursor wins.
- Every user-visible string goes through `i18n::strings()`, with both languages filled in.
- The Recycle Bin is a tab path like any folder (`fs::RECYCLE_BIN`): use `fs::parent`, not `Path::parent`, and `list_folder`, not `fs::list`, for what a tab shows. Its items' `path` is the bin's `$R…` file and `origin` where they were: they never go to the clipboard, a drag or a rename; restores and permanent deletes go through `FileOp::Restore` / `Purge`, which drop the `$I…` files.
- Drop zones have a `dnd::Target`: a folder (copy / move), the favorites heading (folders become favorites) or the Recycle Bin (delete to it).
- Anything the app writes per user goes next to the settings file (`settings::Location`), so portable mode stays portable.
- New settings: add a field to `Settings` (keep `#[serde(default)]` so old files still load) and change it only through `Settings::apply`.
- Tab drag between windows: the window under the cursor comes from `WindowFromPoint`, matched against this process's taut windows, else against the property `FileManager.Window` on the windows of other instances (they get the tab as JSON through `WM_COPYDATA`; bump `taut_host` protocol when `TabCargo` changes incompatibly). Every window is opened through `taut_host`.
- Filesystem I/O goes off the UI thread. Discard stale listing results with a generation counter.
- Testing by hand while the user may be running the app: build with `CARGO_TARGET_DIR=target/claude-test` and start that exe with `APPDATA` pointed at a scratch folder, so their running copy and their settings are left alone.
- Commits: never add `Co-Authored-By: Claude …` or other AI attribution lines to commit messages or PRs. The author is Paolo only.

## Release
- `.github/workflows/release.yml` builds on `windows-latest` only, and only on `v*` tags. It publishes a GitHub Release with `filemanager-portable.exe` plus a zip of it.
- The same job also builds the MSI and the NSIS setup with `installer/build.ps1` (NSIS from choco, WiX as a dotnet tool) and attaches them.
- Two builds: the installers ship the installed one (settings in `%APPDATA%`), built first; then `--features portable` rebuilds the exe for `filemanager-portable.exe` and the portable zip. Keep that order: `build.ps1 -SkipBuild` takes whatever is in `target/release`.
- To release: bump `version` in `Cargo.toml`, commit, `git tag vX.Y.Z`, `git push origin main vX.Y.Z`.

## Status / TODO
- [ ] Verify the native context menu by hand (including the "Send to" / "Open with" submenus)
- [x] Watcher on the visible folder only (`SHChangeNotifyRegister`, not recursive)
- [x] Multi-selection, rename (F2), copy/move/delete via `IFileOperation`, clipboard (CF_HDROP)
- [x] Drag & drop out to Explorer and in from it, onto folders, tabs, favorites, drives and the breadcrumb
- [x] Tabs between separate instances, live tab reordering
- [ ] Verify by hand: tab drag between two instances, file drag and drop both ways, rename, clipboard with Explorer, delete confirmations
- [x] Marquee (rubber band) selection
- [x] Windows 11 style context menu with Explorer's entries, dark native menu
- [x] Recycle Bin (browse, restore, delete for good, empty, drop to delete), favorites by dropping folders on their heading
- [x] Cover Flow view with photo / video filter; shortcuts shown as shortcuts; settings for hidden files and extensions
- [ ] Verify by hand: the new menu (keyboard, submenus, Explorer's entries run), Cover Flow (drag, wheel, bar, the resize handle), the Recycle Bin (restore, delete for good, empty)
- [x] Folder sizes on demand (off by default, exclusions editable in the settings)
- [ ] Verify by hand: folder sizes (the "…" then the size, sorting by size, F5, turning them off, the exclusions editor)
- [ ] Persistent tabs (in `Settings`)
- [ ] Search through the Everything SDK
- [ ] Future: remote file sources (SFTP, NFS, other network storage) browsed like folders (asked in issue #1). Same rules: lazy listing, bounded caches, I/O off the UI thread, cancellable
