# Rune upgrade and cleanup plan

Glasshouse uses Rune (`github.com/anomalyco/rune`) as a drawing library. It builds every view from
`el()`, `row()`, `col()` and `text()`, and does by hand much of what Rune and its component crate
`rune-kit` already provide. The pin is also far behind. This plan:

- brings Glasshouse onto current Rune
- replaces the hand-made pieces with Rune's own
- extracts Glasshouse's terminal look into a crate that other apps can use. The reveille.dev native
  files client is the first user.

> Name clash: **docs.rune.build is a different project.** It documents an IDE written in Go
> (`github.com/unstablebuild/rune`). Glasshouse depends on **anomalyco/rune**, a Rust UI framework
> whose docs live in its repo (`crates/rune/README.md`, `crates/rune-kit/README.md`) and at
> anoma.ly/rune/components. The Go IDE is still a good reference for *product* ideas: one binary
> with `--gui`, `--tui` and `--headless` modes, a keyboard-first command prompt, and a fuzzy
> location picker. It is not a dependency.

## Findings (checked 2026-12-03 against Glasshouse v0.1.7)

| # | Issue | Where | Effect |
| --- | --- | --- | --- |
| 1 | **Rune pin is 1,880 commits behind `dev`** (`428e23be`, 2026-11-12, vs 2026-12-02). Glasshouse now pins the `macos-tray` branch of the fork `github.com/jasonkolodziej/rune` (`d9ab3302`): `428e23be` plus two commits, a macOS menu-bar backend for Rune's tray (`crates/rune/src/tray/macos.rs`) and `WindowHandle::on_minimize_button`, so it is just as far behind. Since then Rune has split out `rune-core`, `rune-text`, `rune-edit`, `rune-gpu`, `rune-image` and `rune-media`, and added `rune-cli` (hot reload) and `rune-spell`. | `Cargo.toml:26`, `[patch.crates-io]` at `Cargo.toml:55-59` | Glasshouse misses fixes: macOS GPU-hang recovery, Wayland IME, Linux CPU-first first frame, and others. Later bumps get harder. `dev` also patches five more crates than the pin (see step 1). |
| 2 | **Notifications shell out** to `osascript` / `notify-send`. | `apps/glasshouse/src/notify.rs` | Fails quietly on Linux without libnotify tools. No Windows support. Spawns a process per notification. `rune-notify` covers all three OSes natively. |
| 3 | **Background work is hand-rolled** with `std::thread` and `mpsc` in 3 app files, fed back through the `Waker` that `main.rs` passes to `setup`. | `apps/glasshouse/src/app.rs`, `session.rs`, `notify.rs` | Duplicates `rune::task::spawn` / `task::serve` and `rune::Latest<T>` (latest-wins queries on a bounded pool). Nothing cancels work. |
| 4 | **No rune-kit at all.** The palette, settings, tabs, sidebar and overlays are built by hand from primitives. | `apps/glasshouse/src/ui/{mod,overlays,settings}.rs` (~3.1k lines in `ui/`, ~4.9k in the whole app) | No virtualization, inconsistent focus and ARIA roles, and more code to maintain. `rune-kit` has `Combobox` / `PopupList` (virtualized fuzzy lists), `Menu` / `context_menu`, `Dialog`, `Toast`, `TabStrip` (drag reorder, tear-out), `Sidebar`, `SplitView`, `Field` / `TextInput`. |
| 5 | **Unused OS integrations:** no `App::menu`, `Tx::popup_menu`, `App::shortcuts`, `App::single_instance`, `on_drop_files`, `App::tray` or `rune::login_item`. | the whole app | No native menu bar or right-click menu. Dropping a file on the grid doesn't paste its path. A second launch opens a second process. |
| 6 | **The agent's "login item" is only described.** The binary's doc comment says it is a login item, but nothing registers it. | `apps/glasshouse-agent/src/main.rs:1` | The agent never starts at login. `rune::login_item` (`dev` only) does **not** fix this as is: it registers the running app itself (on macOS through `SMAppService.mainAppService`), so calling it from Glasshouse would register the terminal, not the separate agent binary. Registering a helper needs its own packaging (for example an `SMAppService.agent` launchd plist in the bundle) or a Rune change. The keychain-entitlement conflict in `docs/Liquid Glass terminal for macOS.md` §"Agent vs. login item packaging" still applies on macOS. |
| 7 | **Secure Enclave key store is a stub.** Every call returns `SecureEnclaveUnavailable`. | `crates/ssh-agent-core/src/key_store.rs:86-113` | The headline security feature doesn't work. `rune::credentials` does **not** fix this: it stores keychain generic passwords, not Secure Enclave keys. Use the `security-framework` crate (SecKey with the Secure Enclave token), still in Rust with no Swift. |
| 8 | **Unix-only code.** 48 `cfg`/`cfg!` sites naming `unix`, `windows` or `target_os` (counted with `grep -rnE 'cfg!?\(.*(unix\|windows\|target_os)'` over `apps` and `crates`). The agent uses Unix sockets. CI and packaging have no Windows. | `crates/shell-integration`, `crates/terminal-core`, `crates/ssh-agent-core`, `crates/glasshouse-security`, `.github/workflows/*`, `scripts/` | Rune and `portable-pty` (ConPTY) both support Windows, so the UI is not what blocks it. |
| 9 | **No logging.** About 6 `eprintln!` calls and no `log` or `tracing`. | workspace | Field bugs (PTY, GPU, agent) can't be diagnosed. |
| 10 | **Headless UI tests cover panes and tabs only.** `apps/glasshouse/src/main.rs` already drives a Rune `Runtime` (`scene_with`) through pane clicks, tab drag/reorder, splits, closing tabs, text selection and the right-click menu. Nothing covers the palette, settings, SSH sidebar or approval card, and there are no accessibility-tree assertions. | `apps/glasshouse/src/main.rs` tests | Regressions in the chrome that step 3 rewrites are caught only by eye. Rune also offers `App::headless_runtime`, `--tree` and `--script` to extend this. |
| 11 | **Repo hygiene.** README lines 93+ and `.github/copilot-instructions.md` are leftover Agent Skills template text. `SAFARI.md` is an unrelated SvelteKit note. | repo root | Confusing for contributors and agents. |

## Plan

Most of steps 2–4 do **not** need the bump: the current pin already has `rune-kit`, `rune-notify`,
`Latest`, `popup_menu`, `on_drop_files`, `single_instance` and `headless_runtime`. Only
`rune::login_item`, `App::tray` and `App::shortcuts` are `dev`-only. Bump first anyway, so nothing is
ported twice against a changing API.

Step 5 is what the reveille.dev client needs. If that client is the priority, the shortest path is
1 → 4a (extend the headless tests) → 3 → 5. Logging, hygiene, Windows and the Secure Enclave work don't block it.

### 1. Bump Rune to current `dev`
- Move `rune` and every `[patch.crates-io]` entry to the same new rev together, as Rune's README
  section "Bumping Rune" says. Take the patch list from `git show <rev>:Cargo.toml` in Rune, not from
  Glasshouse's current list: at `dev` (2026-12-02) it is nine crates — `wgpu-hal`, `naga`, `winit`,
  `sctk-adwaita`, `parley_engine`, `accesskit_windows`, `accesskit_atspi_common`, `accesskit_unix`
  and `accesskit_macos` — five more than the four Glasshouse patches today.
- Check `cargo check` prints no ``Patch `…` was not used in the crate graph`` warnings.
- Re-check the zbus "unmaintained" advisories left open after #9 (for example with `cargo audit`):
  `dev` patches `accesskit_unix`, which pulls in zbus, so they may change. Unverified.
- Fix compile breaks. Expect them in:
  - `KeyPolicy` and other exhaustive matches
  - `rune-kit` handler signatures
  - offscreen sRGB defaults: `--snap` through `App` is unaffected
- Re-take the screenshots in `docs/screenshots` and compare them by eye.
- Run Rune's own `scripts/check_rune_pins.py` in CI (fetch it at the pinned rev) rather than
  writing a Glasshouse-specific checker; it is what Rune's README recommends.
- Add Rune `features = ["tooling"]` to release builds only if headless flags should ship. Debug
  builds already have them.

### 2. Swap hand-made pieces for Rune built-ins
- `notify.rs` → `rune-notify`. Keep the tab-name title prefix as the anti-spoofing rule.
- `std::thread` + `mpsc` → `rune::task::spawn` / `task::serve`, with `Latest<T>` for the history
  and search queries. Keep `terminal-core`'s PTY reader thread if it needs its own thread, but have
  it hand data over with `task::serve`.
- Add a native menu bar (`App::menu`), right-click menus on the grid and tabs
  (`Tx::popup_menu`), global shortcuts (`App::shortcuts`) and `App::single_instance`.
- `on_drop_files` on the grid pastes shell-quoted paths, like Terminal.app.
- **Blocked:** start the agent at login, behind a setting that is off by default. Two blockers:
  - the macOS keychain-entitlement question in `docs/Liquid Glass terminal for macOS.md`
    §"Agent vs. login item packaging";
  - helper registration and packaging: `rune::login_item` registers the main app, not a helper, so
    the agent needs its own launchd plist / `SMAppService.agent` in the bundle (and equivalents on
    Windows and Linux) or an upstream Rune API for helpers.

### 3. Adopt rune-kit around the grid
Land the headless tests from step 4a first: this step rewrites most of the chrome, and those tests
are what catch regressions in it.

The terminal grid stays custom: it is content. Move the chrome around it to rune-kit:
- command palette → `Combobox` / `PopupList`
- tabs → `TabStrip` (with drag reorder and tear-out)
- SSH host sidebar → `Sidebar` + `SidebarRow`
- settings → `Field` + `TextInput` / `Switch` / `Select`
- approval card → stays **non-modal**. It deliberately never takes focus (`ui/overlays.rs`) and
  stays visible during the password fallback (`session.rs`), so the user can type into the terminal
  while sudo waits. rune-kit's `Dialog` traps focus and makes the background inert, so it must not
  be used here; restyle the card with `Kit` tokens instead.
- notices → `Toast`

Map `crates/design-system` tokens into a rune-kit `Kit` (`Kit::from_palette` or a full `Kit`), so
APCA contrast stays the source of truth.

### 4. Tests, logs, hygiene
**4a — before step 3:**
- Extend the existing `Runtime` tests in `apps/glasshouse/src/main.rs` (or move them to
  `App::headless_runtime`) to cover:
  - palette open, filter and run
  - tab split and close
  - settings round-trip
  - approval card: shown during sudo without taking focus; keys still reach the terminal

  Add accessibility-tree goldens through `--tree`.

**4b — any time:**
- Add `tracing` + `tracing-subscriber` with a rolling file in the settings directory, and a
  "Copy diagnostics" command.
- Remove the template text from README and `copilot-instructions.md`. Move `SAFARI.md` to the
  reveille.dev repo or delete it.

### 5. Extract the terminal look into a shared crate
New crate `crates/glasshouse-ui`: Glasshouse's look as reusable rune-kit-based parts, with no
terminal or PTY dependencies. It contains:
- monospace grid text styles and the frosted-glass chrome (`SystemMaterial`)
- status and trust lines
- command palette and command-prompt line (`:` commands with history and fuzzy completion,
  modelled on the Go Rune IDE's prompt)
- a keyboard-first list or tree with a preview pane
- theme loading from `terminal-theme`

The reveille.dev files client depends on this crate by git rev. It then looks and feels like
Glasshouse and the Rune IDE (GPU-drawn, terminal-styled, keyboard-driven) without copying UI code.

### 6. Windows
Do this after steps 1–4.
- Port `terminal-core` to ConPTY through `portable-pty`.
- Give the agent a named-pipe transport (Windows OpenSSH uses `\\.\pipe\openssh-ssh-agent`).
- Stub `glasshouse-security` process inspection on Windows.
- Add `windows-latest` to CI and an MSI to `scripts/`.

### 7. Secure Enclave key store
Implement `SecureEnclaveKeyStore` with `security-framework` (non-exportable P-256 keys with a
user-presence access control) behind the existing trait.

`SoftwareKeyStore` stays test- and development-only. It keeps keys only in memory and never prompts,
and `AgentServer::new` installs no approver, so as a production fallback it would lose keys on
restart and let unrestricted keys sign without confirmation. Other OSes need their own backend —
persistent storage plus an approver passed to `AgentServer::with_approver` — before the agent ships
there.

## Out of scope
- Replacing Rune: it already covers tray, menus, dialogs, notifications, credentials, login items,
  drag and drop, multi-window, accessibility and headless testing across macOS, Windows and Linux.
- A TUI mode for Glasshouse: it is itself a terminal.
