# On-Demand Frame Snapshot Diagnostics

`gdk-gpu` includes an opt-in, dual-backend (Native Metal and host D3D12 / D3DMetal) single-frame snapshot dumper implemented in `crates/gdk-gpu/src/snap.rs`.

It is designed for both command-line debugging and launcher UI integration via a simple file-based trigger (`<dir>/go` -> `<dir>/done`) with no IPC sockets or code coupling required.

## Performance Overhead

- **Disabled (`MACBOX_SNAP_DIR` unset):** Zero overhead. All hooks short-circuit on a relaxed atomic / `OnceLock` check; no GPU copies, extra syncs, or files are created.
- **Armed (`MACBOX_SNAP_DIR` set, idle):** Negligible overhead. Embedded shader debug names are extracted once per unique shader container at creation time, and `Present` checks whether `<dir>/go` exists once per frame.
- **Capturing (1 frame after `<dir>/go`):** Briefly stalls (~1–2 seconds) to drain in-flight GPU work, read back selected textures/buffers, tonemap PNGs, write `summary.txt`, and create `<dir>/done`. Gameplay resumes at full speed afterward.

## Launch-Time Environment Variables

All `MACBOX_SNAP_*` variables are read **once at process startup** into a `OnceLock`. A launcher must set them in the child process environment when starting the game.

| Variable | Default | Description |
| --- | --- | --- |
| `MACBOX_SNAP_DIR` (or `MACBOX_SNAP`) | *(unset = disabled)* | Output directory for snapshots. Under Wine, this **must** be a Windows `Z:\...` path (e.g. `Z:\Users\<user>\snaps`). Create the host POSIX directory before launching. Passing a POSIX `/...` path under Wine prevents the game from seeing `<dir>/go` and emits a startup warning. |
| `MACBOX_SNAP_PIPES` | *(empty)* | Optional comma-separated filter of pipelines whose post-pass UAV textures, UAV buffers, and RT0 are dumped. Each token is either a **hex shader-hash prefix** (e.g. `deadbeef`, optional `0x`) or a **case-insensitive substring** of `stage_label` (formatted as `cs:<name>` or `vs:<name>+ps:<name>`, e.g. `CS_Lighting,CS_PostProcess`, or `cs:` to match all compute passes). When left empty, `present.png` and shadow maps are still captured. |
| `MACBOX_SNAP_SHADOWS` | `1` | `1` / `0` (`false`, `off`, `no`) — include square/D16 depth-only shadow maps in the snapshot. |
| `MACBOX_SNAP_TRACE` | *(off)* | Optional comma-separated extra trace sections written to `summary.txt`: `shadow` (depth-twin / clear / discard lifecycle), `rg11` or `reflect` (half-res `R11G11B10F` reflection reads/writes), `used` (bound input textures on matched passes), or `all`. Leave unset by default to keep captures fast. |

### macOS <-> Wine Path Conversion

- **Host POSIX -> Wine (`MACBOX_SNAP_DIR`):** prepend `Z:` and replace `/` with `\` (e.g. `/Users/alice/snaps` -> `Z:\Users\alice\snaps`).
- **Wine -> Host POSIX (reading `<dir>/done`):** strip leading `Z:` / `z:` and replace `\` with `/`.

## Capture Lifecycle & Trigger Protocol

The dumper runs as a 4-phase state machine across `Present`:

1. **Idle (`0`) -> Warmup (`1`):** `Present` detects `<dir>/go`, deletes `<dir>/go` and any stale `<dir>/done`, and drains 1 frame.
2. **Capturing (`2`):** Records draws/dispatches for the next full frame, scheduling GPU->CPU readbacks for matching passes, shadow maps (if enabled), and optional trace hooks.
3. **PendingDump (`3`) -> Idle (`0`):** Waits 1 frame for pipelined command lists to finish on the GPU, decodes/tonemaps textures to PNGs, writes `summary.txt`, writes `<dir>/done`, and returns to Idle.

### Launcher Button Protocol

When the user clicks a **Capture Frame Snapshot** button in a launcher:

1. **Gate re-entry:** Disable the button (show a "Capturing..." state) until the capture finishes or times out so rapid double-clicks do not race.
2. **Trigger capture:**
   - Remove `<host_dir>/done` if it exists.
   - Create an empty file at `<host_dir>/go`.
3. **Wait for completion:** Poll every ~100–200 ms (or watch the directory via `FSEvents`) for `<host_dir>/done`, with a timeout (e.g. 15–20 seconds) in case the game is paused or exited.
4. **Read `<host_dir>/done`:** Its contents are a single line containing the Wine path to the newly created snapshot directory, for example:
   ```text
   Z:\Users\alice\snaps\metal-snap-001-f1234
   ```
   Convert this back to a host POSIX path to display `present.png`, open `summary.txt`, or reveal the folder in Finder.
5. **Re-enable the button:** Each trigger increments the sequence counter automatically (`metal-snap-001-f<frame>`, `metal-snap-002-f<frame>`, or `d3d12-snap-001-f<frame>` under D3DMetal).

### CLI Trigger One-Liner

```bash
DIR="/path/to/snaps"
rm -f "$DIR/done" && touch "$DIR/go" && while [ ! -f "$DIR/done" ]; do sleep 0.2; done && cat "$DIR/done"
```

## Log Lines for Live UI Status

If a launcher tails stdout/stderr in a log view, `snap.rs` emits structured `tracing` events with the `MACBOX_SNAP` prefix:

| Level | Message | Meaning |
| --- | --- | --- |
| `INFO` | `MACBOX_SNAP enabled (create <dir>/go to capture a frame)` | Startup confirmation; snapshots are armed. |
| `WARN` | `MACBOX_SNAP_DIR starts with '/' under Wine; use a Z:\... path so the game can see <dir>/go` | Misconfigured POSIX path under Wine. |
| `INFO` | `MACBOX_SNAP: trigger detected, draining frame before capture` | Game picked up `<dir>/go` (Phase 0 -> 1). |
| `INFO` | `MACBOX_SNAP: armed for next frame (metal\|d3d12)` | Recording the next frame (Phase 1 -> 2). |
| `INFO` | `MACBOX_SNAP: captured commands (metal\|d3d12), waiting 1 frame for GPU execution` | GPU readbacks submitted (Phase 2 -> 3). |
| `INFO` | `MACBOX_SNAP: DONE` *(fields: `snap`, `frame`, `dir`, `calls`, `shadows`, `bufs`)* | Outputs and `<dir>/done` written (Phase 3 -> 0). |

## Output Folder Layout

Each capture writes to `<host_dir>/<backend>-snap-<NNN>-f<frame>/`:

- `summary.txt` — backend, frame number, counts, `=== MATCHED CALLS ===`, `=== PRESENT & SHADOW MAPS ===`, `=== INLINE PASS TEXTURES ===`, `=== UAV BUFFERS ===`, plus optional `=== SHADOW TRACE ===` / `=== PASS TRACE ===` sections when `MACBOX_SNAP_TRACE` is enabled. Every texture entry includes dimensions, format, per-slice `min`/`max`/`mean`/`nz%`/`full%`, and a BLAKE3 hash.
- `present.png` — tonemapped presented frame (downsampled 2x if wider than 1920px).
- `shadow-<idx>-<hash>-<W>x<H>x<slices>-f<fmt>.png` — depth shadow maps (when `MACBOX_SNAP_SHADOWS=1`).
- `pass-<ord>-<hash>-<tag>-<W>x<H>x<slices>-f<fmt>.png` — post-pass UAV textures and RT0 for passes matching `MACBOX_SNAP_PIPES` (array textures are laid out as a contact-sheet grid; multi-slice `R32_UINT` light-mask arrays also emit `*-combined.png`).
- `buf-<ord>-<hash>-slot<N>.bin` — raw UAV buffer dumps (up to 256 KB per buffer) for matched passes.

## Recommended Launcher UI Controls

- **Pre-launch (Diagnostics / Logging settings):**
  - **Enable Frame Snapshots** toggle: creates a session subfolder under the launcher's log directory and sets `MACBOX_SNAP_DIR` as its `Z:\...` path.
  - Optional collapsible **Advanced** section: **Pass Filter** text box (`MACBOX_SNAP_PIPES`), **Include Shadows** checkbox (`MACBOX_SNAP_SHADOWS`, default on), and **Extra Traces** checkboxes (`shadow`, `rg11`, `used` -> `MACBOX_SNAP_TRACE`).
- **In-session (Logging toolbar):**
  - **Capture Frame Snapshot** button (enabled only when launched with snapshots armed): runs the `go` -> `done` handshake and appends a clickable snapshot entry with a `present.png` preview and a **Reveal in Finder** action.
