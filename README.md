# Mac wdw

An i3 / AeroSpace-style tiling window manager for macOS, written in Rust.

* One daemon, one config file (`config.toml`), a CLI for **every** function.
* i3-like container tree (splits, flips, resize, swap), workspaces, floating windows.
* Windows can be targeted singly or in bulk (by id list, app regex, title regex, workspace, or `--all`).
* Generic **event system**: listen to any other app (process output, polled commands, sockets),
  react with mac-wdw commands or shell commands — e.g. Sketchybar integration.

## Install

```sh
cargo build --release
cp target/release/mac-wdw /usr/local/bin/
mac-wdw config-init            # writes ~/.config/mac-wdw/config.toml
mac-wdw daemon                 # grant Accessibility permission when asked
```

System Settings → Privacy & Security → **Accessibility**: enable your terminal (or the app that launches `mac-wdw`).
Recommended: keep all windows on **one macOS Space** (mac-wdw implements its own workspaces).

## CLI

```
mac-wdw daemon | reload | quit | ping | config-init | config-path
mac-wdw focus <left|right|up|down>          mac-wdw focus-window [selector]
mac-wdw move <dir>                          mac-wdw workspace <name>
mac-wdw focus-monitor <target>              mac-wdw move-to-monitor <target> [selector]
mac-wdw move-workspace-to-monitor <target>  mac-wdw list-monitors
mac-wdw move-to-workspace <name> [selector] mac-wdw float [on|off|toggle] [selector]
mac-wdw close [selector]                    mac-wdw frame <x> <y> <w> <h> [selector]
mac-wdw split <horizontal|vertical>         mac-wdw flip
mac-wdw layout <horizontal|vertical|accordion-horizontal|accordion-vertical>
mac-wdw balance [--all]                     # equal widths AND heights again
mac-wdw resize <width|height> <+/-percent>  mac-wdw retile
mac-wdw list-windows [selector]             mac-wdw list-workspaces | status
mac-wdw emit <event> [payload]              mac-wdw subscribe [--event NAME]
mac-wdw listen <name> (--exec CMD | --poll CMD [--interval-ms N] | --socket PATH) [--event NAME]
```

Selector flags (combine freely; no flag = focused window):
`--id 12,13`  `--app 'Google Chrome'` (regex)  `--app-id '^com\.apple\.Safari$'` (bundle id, regex)  `--title 'Pull request'` (regex)  `--workspace 2`  `--monitor 2`  `--all`

```sh
mac-wdw move-to-workspace 3 --app '^(Chrome|Safari)$'      # many windows at once
mac-wdw frame 100 100 900 600 --id 4182                     # one window, floating at a frame
mac-wdw float on --title 'Preferences'
mac-wdw list-windows --workspace 2 | jq '.[].title'
```

## Config (`~/.config/mac-wdw/config.toml`)

See the commented [`config.toml`](config.toml). Sections: `[general]`, `[gaps]`, `[[rules]]`
(window rules: workspace / floating / ignore), `[[listeners]]`, `[[on]]`.
Every string in `run = [...]` and `general.startup` is an ordinary CLI command line.
Reload with `mac-wdw reload` (listeners are restarted).

## Balancing sizes

After resizing by hand, `mac-wdw balance` resets every split of the current workspace to equal shares, widths and
heights alike (`--all`: every workspace). Sizes from `window_tree.json` are restored with `mac-wdw reload`.

## Matching apps: `app`, `app_id`, `title`

Everywhere windows are matched (`[[rules]]`, `window_tree.json` slots and floating entries, CLI selectors) you can use:

* `app`: application name (regex), e.g. `"^Safari$"`
* `app_id`: **bundle identifier** (regex), e.g. `"^com\\.apple\\.Safari$"`. Stable across languages and renames.
* `title`: window title (regex)

All the criteria you give must match. Find a window's ids with
`mac-wdw list-windows | jq -r '.[] | "\(.app)\t\(.app_id)"'` (or `osascript -e 'id of app "Safari"'`).
`app_id` is also exported to `[[on]]` rules as `MAC_WDW_APP_ID` (events `window_created`, `focus_changed`).

## Predefined layout: `window_tree.json`

Lives next to `config.toml` (`mac-wdw config-init` writes a commented sample; reload with `mac-wdw reload`).
It describes, per workspace, a tree of containers and window *slots*:

```json
{ "workspaces": [ { "name": "1", "root": {
    "layout": "horizontal",
    "children": [
      { "window": { "app": "^Code$" }, "size": "2/3" },
      { "layout": "vertical", "children": [
          { "window": { "app": "^Terminal$" }, "size": "60%" },
          { "window": { "app": "^Safari$" } } ] } ] } } ],
  "floating": [ { "match": { "app": "^Calculator$" },
                  "size": { "width": 360, "height": 520 }, "position": "top-right" } ],
  "floating_defaults": { "size": { "width": "50%", "height": "60%" }, "position": "center" } }
```

* **`layout`**: `horizontal` (left/right), `vertical` (top/bottom), `accordion-horizontal`, `accordion-vertical`
  (windows overlap, each keeping a `[layout] accordion_padding` strip visible; the focused one is raised).
* **`window`**: a slot. `app` / `title` are regexes; `{}` accepts any window opening on that workspace.
  A window opening anywhere that matches a slot goes to that slot's workspace.
* **Sizes: `width` / `height` / `size`**: `"2/3"` or `"25%"` claim that share of the parent; plain numbers are
  weights; no size = fair share of what is left. (`[ "2/3", {} ]` → 2/3 and 1/3; `[ {}, {}, {} ]` → thirds.)
  The children of a `horizontal` container share its **width** (`"width": "2/3"`), the children of a `vertical`
  container share its **height** (`"height": "1/4"`); `size` is the shorthand for whichever applies. A window's
  height inside a row comes from stacking: put it in a `vertical` container and set `height` on the children.
  Using the wrong one (e.g. `height` in a horizontal container) is rejected with an explanation.
* **Empty slots take no space** (siblings share the room); a window that later fills the slot gets its share back.
* **`floating`**: windows matching `match` open floating with `size` / `position` (pixels, `"40%"` of the monitor's
  usable area, or an anchor such as `center`, `top-right`, or `{ "x": "10%", "y": 40 }`). Optional `workspace`.
  `floating_defaults` applies to every other window that opens floating.
* Precedence for a new window: `ignore` rule > JSON floating > JSON slot > `[[rules]]` > `default_layout`.

## Drop preview and minimum size

```toml
[layout]
min_width  = 300   # an edge drop never splits a window below this; 0 = no limit
min_height = 200

[drop_preview]
enabled      = true
fill_color   = "#338CFF40"   # "#RRGGBB" or "#RRGGBBAA" (AA = opacity)
border_color = "#338CFFF2"
text_color   = "#FFFFFF"
label_color  = "#000000BF"   # behind the text
```

The values shown are the defaults. `mac-wdw reload` applies changes.

## Tiled windows behave like i3

With `[layout] lock_tiled = true` (default) a tiled window never stays where you leave it. Grab it with the
mouse (title bar or border, **no modifier needed**), and when you let go it is re-attached and everything is
laid out again:

| what you do | what happens |
|---|---|
| drop it on the **centre** of another window (middle 30% × 30%) | they share an accordion (stack) |
| drop it on another window's **left / right / top / bottom edge** (outer 20%) | it is inserted beside that window, or beside the whole stack it is in |
| the same, but a window would end up under `min_width` × `min_height` | it is stacked instead |
| drop it **anywhere else on** another window | the two swap places |
| drop it on another monitor | the same zones apply to a window there; an empty monitor takes it |
| drop it anywhere else | it returns to its own place |
| drag a window's **left/right border** | the width split moves (the neighbour gives way), and sticks |
| drag a window's **top/bottom border** | the height split moves the same way (needs a window above/below to trade with) |
| click the green zoom button | snaps back |

While the button is held the window follows the pointer, and an overlay outlines where it would land and names the
action (also for modifier drags). Apps that refuse the exact
size (e.g. Terminal's character grid) are left alone. Floating windows move freely. The mouse button and pointer
are *polled* (no extra permission); reaction time is `[general] poll_interval_ms` after you release (default 150).
Set `lock_tiled = false` to let tiled windows be moved freely.

## Modifier + mouse (i3 `floating_modifier`)

`[mouse] enabled / modifier / move_button / resize_button` (default: hold **alt**; left button moves, right resizes).
Works anywhere on a window and the click is consumed (the app underneath never sees it).

| | move | resize |
|---|---|---|
| floating | follows the pointer | corner nearest the grab point |
| tiled | follows the pointer; **drops like a title-bar drag** (stack, split or swap, see above) | moves the split boundary |

Needs the Accessibility permission (CGEventTap). `modifier` accepts `alt`, `cmd`, `ctrl`, `shift` or `"cmd+shift"`.

## Tiling vs. floating by default

`[general] default_layout = "tiling" | "floating"` decides what happens to windows no rule matches.
`[[rules]]` override it per app/title with `floating = true|false`; `float on|off|toggle` changes it at runtime.

## Multiple monitors

Every monitor shows one workspace; workspaces are global. `workspace N` shows N on the focused monitor
(or jumps to the monitor already showing it). Pin workspaces with `[monitors.assign]` (`"3" = "2"`).
A *monitor target* is `left|right|up|down|next|prev|main|<number, left→right>|<name regex>`.

* `focus <dir>` / `move <dir>` continue onto the neighbouring monitor at a screen edge.
* New windows join the workspace of the monitor they open on; dragging a window to another monitor moves it there.
* Hot-plugging is handled (`monitors_changed` event). A removed monitor's workspace is parked until you switch to it.

## Listening to other apps

```
 external app ──► listener (process | poll | socket) ──► Event ──► [[on]] rules ──► run / exec
 any script   ──► mac-wdw emit NAME PAYLOAD ───────────────┘          ▲
 mac-wdw itself ──► workspace_changed, focus_changed, window_* ───────┘
```

| listener kind | behaviour |
|---|---|
| `process` | long-running command; each stdout line is an event; auto-restarts |
| `poll`    | command run every `interval_ms`; an event fires when its output changes |
| `socket`  | connects to a unix socket; each line is an event; auto-reconnects |

Rule actions: `run = ["workspace {n}"]` (placeholders `{payload}`, `{event}`, `{1}`, `{name}`, event data keys)
and `exec = "shell"` (env: `MAC_WDW_EVENT`, `MAC_WDW_PAYLOAD`, `MAC_WDW_<KEY>`, `MAC_WDW_<n>` for captures).
Built-in events: `workspace_changed`, `focus_changed`, `window_created`, `window_destroyed`,
`window_moved`, `window_floating`, `monitor_changed`, `monitors_changed`, `workspace_moved`, `config_reloaded`.

### Sketchybar, both directions

```toml
# mac-wdw → Sketchybar   (sketchybarrc: sketchybar --add event mac_wdw_workspace_change)
[[on]]
event = "workspace_changed"
exec  = "sketchybar --trigger mac_wdw_workspace_change WORKSPACE=\"$MAC_WDW_PAYLOAD\""

# Sketchybar → mac-wdw, push style: item click_script="mac-wdw emit sketchybar.workspace space.3"
[[on]]
event = "sketchybar.workspace"
match = '^space\.(?P<n>\w+)$'
run   = ["workspace {n}"]

# Sketchybar → mac-wdw, pull style: react whenever a queried value changes
[[listeners]]
name = "sketchybar.workspace"
kind = "poll"
command = "sketchybar --query spaces | jq -r '.label.value'"   # adapt to your bar
interval_ms = 250
```

## Architecture

```
src/
├── domain/          pure logic: geometry, tiling tree, workspace, window, Command/Selector
├── application/     use cases + ports: WindowManager, Reactor (event→action), config model,
│                    protocol (Event/Request/Response), WindowBackend trait
├── infrastructure/  adapters: macOS AX backend, mock backend, unix-socket IPC,
│                    listeners (process/poll/socket), config.toml loader
└── interface/       clap CLI, daemon runtime (actor loop wiring it all)
```

Dependencies point inward only. The daemon is a single actor owning the `WindowManager`;
IPC connections, listeners and the poll timer feed it through one channel.
The core is fully testable without macOS (`cargo test`, mock backend).

## Known limitations (first iteration)

* Monitor names are `display-<id>` (name-regex targets are limited until NSScreen names are added).
* Inactive workspaces are parked at the bottom-right corner (no public macOS "hide window" API).
* Windows are discovered by polling (`poll_interval_ms`), not AX observers.
* Minimized / native-fullscreen windows are ignored.
* `move` swaps with the neighbour rather than re-parenting into containers.
* Mouse dragging uses a CGEventTap that I could only test with mocks, not on a real Mac: check it first.
* No built-in key bindings — bind keys with skhd / Karabiner / Raycast calling `mac-wdw ...`.
