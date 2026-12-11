//! Per-window geometry persistence — size and position, in AppKit points.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tauri::{
    plugin::TauriPlugin, AppHandle, LogicalPosition, LogicalSize, Manager, Monitor, RunEvent,
    Runtime, Window, WindowEvent,
};

/// On-disk schema version. Bump when the shape of a persisted entry changes; an unrecognised
/// version is discarded rather than migrated, so a format change costs one reset, not a
/// migration path carried forever.
const SCHEMA_VERSION: u32 = 1;

/// Floor for a restored dimension, so a corrupt or degenerate stored size can't produce an
/// effectively invisible window.
const MIN_DIM: f64 = 200.0;

/// A window rectangle in **AppKit points**, top-left origin.
///
/// Points — not physical pixels — are the only coherent cross-monitor unit on macOS: physical is
/// points × the scale factor of whichever screen the window occupies, so a value saved on a 2x
/// display and applied on a 1x one is out by the ratio. Points make that failure unrepresentable.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
struct Rect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl Rect {
    fn right(&self) -> f64 {
        self.x + self.width
    }

    fn bottom(&self) -> f64 {
        self.y + self.height
    }

    /// Area of the intersection with `other`, or 0.0 when they don't overlap.
    fn overlap_area(&self, other: &Rect) -> f64 {
        let w = (self.right().min(other.right()) - self.x.max(other.x)).max(0.0);
        let h = (self.bottom().min(other.bottom()) - self.y.max(other.y)).max(0.0);
        w * h
    }
}

#[derive(Deserialize)]
struct Store {
    version: u32,
    #[serde(default)]
    windows: HashMap<String, Rect>,
}

#[derive(Serialize)]
struct StoreRef<'a> {
    version: u32,
    windows: &'a HashMap<String, Rect>,
}

/// Parse a store file. Anything unreadable — bad JSON, a version this build doesn't know — is an
/// empty store, never an error and never a panic: a corrupt file must cost the user their saved
/// bounds, not their app launch.
fn decode(bytes: &[u8]) -> HashMap<String, Rect> {
    match serde_json::from_slice::<Store>(bytes) {
        Ok(store) if store.version == SCHEMA_VERSION => store.windows,
        _ => HashMap::new(),
    }
}

fn encode(windows: &HashMap<String, Rect>) -> Vec<u8> {
    serde_json::to_vec_pretty(&StoreRef {
        version: SCHEMA_VERSION,
        windows,
    })
    .unwrap_or_else(|_| b"{}".to_vec())
}

/// Fit `saved` inside `work`: shrink an over-large size, then slide the origin so the whole
/// window sits within the work area.
///
/// This is the safety net that makes the reported failure — a window restored bigger than its
/// screen — impossible by construction, independent of how the stored value was produced.
fn clamp_to_work_area(saved: Rect, work: Rect) -> Rect {
    // `.max(MIN_DIM)` before `.min(work.width)` — not the reverse — so the work-area cap always
    // wins: a work area narrower than MIN_DIM (a pathologically small screen) must still bound the
    // result, even though that means falling below the floor. "Never larger than the work area" is
    // the module's headline guarantee; MIN_DIM is a best-effort floor subordinate to it.
    let width = saved.width.max(MIN_DIM).min(work.width);
    let height = saved.height.max(MIN_DIM).min(work.height);
    // `.max(work.x)` keeps the clamp range non-empty when MIN_DIM exceeds the work area (a
    // pathologically small screen); `f64::clamp` panics if min > max.
    let x = saved.x.clamp(work.x, (work.right() - width).max(work.x));
    let y = saved.y.clamp(work.y, (work.bottom() - height).max(work.y));
    Rect {
        x,
        y,
        width,
        height,
    }
}

/// Index of the work area `saved` overlaps most, or `None` when it overlaps none of them (the
/// display it was saved on is gone).
fn pick_monitor(saved: Rect, work_areas: &[Rect]) -> Option<usize> {
    work_areas
        .iter()
        .enumerate()
        .map(|(i, work)| (i, saved.overlap_area(work)))
        .filter(|(_, area)| *area > 0.0)
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(i, _)| i)
}

/// Filename for the geometry store: [`config_scoped_filename`] with the `window-geometry` stem.
pub fn geometry_filename(config_path: &Path) -> String {
    config_scoped_filename("window-geometry", config_path)
}

/// Filename for an app's per-config state store, scoped per config file:
/// `.{stem}-{fnv1a_64(canonicalize(config_path)):016x}.json`.
///
/// App state is keyed by Tauri label *within one file*, and two different configs can reuse a
/// window title (`just run`'s `examples/config.toml` vs a real `~/.config/<app>/config.toml`), so
/// the filename is scoped by a stable hash of the canonicalized config path to keep their state
/// separate. Moving or renaming the config orphans its saved state — acceptable; the path is
/// otherwise stable.
///
/// **The policy is shared; only the *path* and the *stem* are app-specific.** Each app resolves
/// its own config path and hands it here, so the canonicalize → hash → format step lives here once
/// — for the geometry store and for any other per-config store an app keeps beside it.
pub fn config_scoped_filename(stem: &str, config_path: &Path) -> String {
    let canonical =
        std::fs::canonicalize(config_path).unwrap_or_else(|_| config_path.to_path_buf());
    format!(
        ".{stem}-{:016x}.json",
        fnv1a_64(canonical.as_os_str().as_encoded_bytes())
    )
}

/// FNV-1a 64-bit hash. Small, deterministic, and — crucially — **stable across Rust toolchains**
/// (unlike `std::hash::DefaultHasher`, whose output isn't guaranteed stable across releases), so
/// the value drives a persistent on-disk filename without risk of a `rust-toolchain.toml` bump
/// silently changing it and resetting every window to default bounds. Pinned by the canonical test
/// vectors below. Non-cryptographic; collision resistance is irrelevant (the input is a single
/// trusted path).
///
/// The crate's one FNV-1a: it also hashes the session seed behind
/// [`crate::web::session::data_store_id`]. This is **not** a drift-capable shadow of the config
/// crates' own `fnv1a_64` (`curator-config`/`warden-config`/`lector-config`'s `hash.rs`) — that
/// copy hashes window *titles* for label identity, a separate domain from this crate's
/// config-*path* and session-seed hashing. Same algorithm by coincidence of both wanting a
/// toolchain-stable hash, not a shared fact to consolidate.
pub(crate) fn fnv1a_64(bytes: &[u8]) -> u64 {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET_BASIS;
    for &b in bytes {
        hash ^= b as u64;
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

/// How a window's bounds persist, as an app's [`plugin_keyed`] mapping answers per label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Persist {
    /// Size and position, stored under this key.
    Bounds(String),
    /// Size only, stored under this key: the window keeps the origin it was built at. Several
    /// windows may share the key (one remembered size per kind of window).
    SizeOnly(String),
    /// Never stored or restored.
    Skip,
}

/// An app's label → [`Persist`] mapping.
type PersistFn = dyn Fn(&str) -> Persist + Send + Sync;

/// Plugin-managed state: the store's filename and its [`Recorder`].
struct GeometryState {
    filename: String,
    recorder: Mutex<Recorder>,
}

/// What the plugin records, driven by window events and free of Tauri, so its response to any
/// order of events is testable. The plugin's closures only snapshot windows and hand the rects
/// here.
///
/// - `aliases` maps a live window's label to the key its bounds save under when that differs (see
///   [`persist_as`]); an entry lives exactly as long as that window.
/// - `gates` holds a restoring window's pre-restore rect.
///
/// **Footgun — the creation gate.** Don't record a restoring window at its creation size. tao
/// applies `set_size` asynchronously, and the restore's first move delivers `Moved`/`Resized`
/// while the window is still at the builder's default size; no event fires when the resize lands.
/// Recording those snapshots would cache the default over the saved rect. The resize can't be
/// waited on either: it lands after a main-queue block queued behind it. So [`Recorder::arm`]
/// keeps the pre-restore rect, snapshots still at that size are skipped, and the first one at any
/// other size (the restore landed, or the user resized) clears it. Meanwhile the cache keeps the
/// saved rect.
struct Recorder {
    persist: Box<PersistFn>,
    cache: HashMap<String, Rect>,
    aliases: HashMap<String, String>,
    gates: HashMap<String, Rect>,
}

impl Recorder {
    fn new(persist: Box<PersistFn>, cache: HashMap<String, Rect>) -> Self {
        Self {
            persist,
            cache,
            aliases: HashMap::new(),
            gates: HashMap::new(),
        }
    }

    fn resolve(&self, label: &str) -> Persist {
        resolve(&*self.persist, &self.aliases, label)
    }

    /// How a newly ready window persists, and the rect to restore it to, if one is stored.
    fn ready(&self, label: &str) -> (Persist, Option<Rect>) {
        let persist = self.resolve(label);
        let saved = match &persist {
            Persist::Bounds(key) | Persist::SizeOnly(key) => self.cache.get(key).copied(),
            Persist::Skip => None,
        };
        (persist, saved)
    }

    /// Arm `label`'s creation gate after a restore: `before` is the window's rect before it,
    /// `fitted` what the restore applied. No gate when there was no restore (`fitted` is `None`)
    /// or it doesn't change the size.
    fn arm(&mut self, label: &str, before: Option<Rect>, fitted: Option<Rect>) {
        match before.zip(fitted).filter(|(b, f)| !same_size(*b, *f)) {
            Some((b, _)) => self.gates.insert(label.to_string(), b),
            None => self.gates.remove(label),
        };
    }

    /// A `Moved` or `Resized` snapshot of live window `label`.
    fn moved(&mut self, label: &str, rect: Rect) {
        if let Some(before) = self.gates.get(label) {
            if same_size(*before, rect) {
                return;
            }
            self.gates.remove(label);
        }
        let persist = self.resolve(label);
        record(&mut self.cache, &persist, rect);
    }

    /// Window `label` is gone: its alias and gate go with it, so a later window on the label
    /// starts clean.
    fn destroyed(&mut self, label: &str) {
        self.aliases.remove(label);
        self.gates.remove(label);
    }

    /// See [`persist_as`].
    fn persist_as(&mut self, label: &str, key: &str, live: bool) {
        rekey(&mut self.cache, &mut self.aliases, label, key, live);
    }

    /// Re-record the live windows' snapshots that [`flushes`] admits.
    fn flush(&mut self, fresh: Vec<(String, Rect)>) {
        for (label, rect) in fresh {
            let persist = self.resolve(&label);
            if flushes(&persist) {
                record(&mut self.cache, &persist, rect);
            }
        }
    }
}

impl GeometryState {
    fn recorder(&self) -> std::sync::MutexGuard<'_, Recorder> {
        self.recorder
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// How window `label` persists: never for a window shell-core owns ([`structurally_excluded`]),
/// else the app's mapping, with a live alias from [`persist_as`] replacing the mapped key.
fn resolve(persist: &PersistFn, aliases: &HashMap<String, String>, label: &str) -> Persist {
    if structurally_excluded(label) {
        return Persist::Skip;
    }
    let alias = |key: String| aliases.get(label).cloned().unwrap_or(key);
    match persist(label) {
        Persist::Bounds(key) => Persist::Bounds(alias(key)),
        Persist::SizeOnly(key) => Persist::SizeOnly(alias(key)),
        Persist::Skip => Persist::Skip,
    }
}

/// The mapping [`plugin`] uses: every window's bounds under its own label, except `skip_labels`.
fn skip_list(skip_labels: &[&str]) -> impl Fn(&str) -> Persist + Send + Sync + 'static {
    let skip: HashSet<String> = skip_labels.iter().map(|s| s.to_string()).collect();
    move |label: &str| {
        if skip.contains(label) {
            Persist::Skip
        } else {
            Persist::Bounds(label.to_string())
        }
    }
}

/// The rect a restore applies: `saved` clamped to `work` for [`Persist::Bounds`]; for
/// [`Persist::SizeOnly`] (`size_only`), `saved`'s size at `current`'s origin, clamped the same way.
fn restored(saved: Rect, current: Rect, size_only: bool, work: Option<Rect>) -> Rect {
    if size_only {
        fit_restored_size(
            Rect {
                x: current.x,
                y: current.y,
                ..saved
            },
            work,
        )
    } else {
        fit_restored_size(saved, work)
    }
}

/// Whether the exit flush re-records a live window. A [`Persist::SizeOnly`] key is shared by
/// every window of a kind, so the Moved/Resized handler's last write (the size last set) stands.
fn flushes(persist: &Persist) -> bool {
    matches!(persist, Persist::Bounds(_))
}

/// The cache key a live window's bounds save under: its alias, else its label.
fn key_for(aliases: &HashMap<String, String>, label: &str) -> String {
    aliases
        .get(label)
        .cloned()
        .unwrap_or_else(|| label.to_string())
}

/// Record a window's bounds under its resolved key; a skipped window records nothing.
fn record(cache: &mut HashMap<String, Rect>, persist: &Persist, rect: Rect) {
    match persist {
        Persist::Bounds(key) | Persist::SizeOnly(key) => {
            cache.insert(key.clone(), rect);
        }
        Persist::Skip => {}
    }
}

/// Move `label`'s stored bounds to `key`, and when `live`, alias the window so later records land
/// there too. A closed window has no live label to alias; its rect just moves.
fn rekey(
    cache: &mut HashMap<String, Rect>,
    aliases: &mut HashMap<String, String>,
    label: &str,
    key: &str,
    live: bool,
) {
    let from = key_for(aliases, label);
    if from != key {
        if let Some(rect) = cache.remove(&from) {
            cache.insert(key.to_string(), rect);
        }
    }
    if live && key != label {
        aliases.insert(label.to_string(), key.to_string());
    } else {
        aliases.remove(label);
    }
}

/// Save `label`'s bounds under `key` from now on, and move what is stored so far, so the window
/// restores from `key` at next launch: a renamed window keeps its live label (Tauri labels are
/// immutable) but launches next time under the label its new title gives it. No-op without the
/// geometry plugin.
pub fn persist_as<R: Runtime>(app: &AppHandle<R>, label: &str, key: &str) {
    let Some(state) = app.try_state::<GeometryState>() else {
        return;
    };
    let live = app.get_window(label).is_some();
    state.recorder().persist_as(label, key, live);
}

/// The windows shell-core owns that must never persist bounds: the home surface and the window
/// form (both `runtime`). Excluded
/// structurally — for **save** as well as restore — rather than by the app's mapping, since
/// every consumer has them and none of them should have to remember to list them. The app's
/// [`Persist::Skip`] covers its own transient windows on top.
///
/// **A detached-tab window is deliberately NOT excluded**, though it is just as ephemeral. What
/// makes it persistable is that its label is *deterministic per tab*: the detach token derives from
/// a durable tab identity (`detach::detached_label`), so `shell-detach:<token>` names the same tab across sessions and its
/// stored rect is meaningful on the next pop-out. The home surface has no such identity to key on
/// — it is a single window whose bounds every state it shows would have to share.
///
/// The consequence, accepted: the store gains one entry per tab ever popped out, never pruned.
/// Ordinary windows already accumulate the same way (a title change orphans an entry), an entry is
/// a handful of bytes, and pruning would need tab-identity knowledge this module deliberately
/// does not have.
#[cfg(feature = "runtime")]
fn structurally_excluded(label: &str) -> bool {
    label == crate::home::HOME_LABEL || label == crate::windows::form::FORM_LABEL
}

#[cfg(not(feature = "runtime"))]
fn structurally_excluded(_label: &str) -> bool {
    false
}

/// A monitor's work area (screen minus menu bar and Dock) in points, converted with **that
/// monitor's own** scale factor. Per-monitor conversion is unambiguous; converting one monitor's
/// rect with another's factor is the bug this module exists to remove.
fn work_area_points(monitor: &Monitor) -> Rect {
    let scale = monitor.scale_factor();
    let area = monitor.work_area();
    Rect {
        x: area.position.x as f64 / scale,
        y: area.position.y as f64 / scale,
        width: area.size.width as f64 / scale,
        height: area.size.height as f64 / scale,
    }
}

/// The window's current rect in points, measured the one way both [`snapshot`] and
/// [`restore_size`] compare against.
///
/// `outer_position` + `inner_size` mirror what restore applies (`set_position` is outer,
/// `set_size` is inner), so the pair round-trips exactly. That round-trip is also why storing
/// `outer_position` alongside `inner_size` in one `Rect` is safe to treat as a single rectangle in
/// `clamp_to_work_area`, rather than a mismatched frame/content pair: it holds only because every
/// window this module manages is built with `TitleBarStyle::Overlay`, which makes the content view
/// span the full frame (no titlebar strip to make the two spaces diverge). A future window built
/// without `Overlay` would have a taller frame than its content size, and clamping the content size
/// against the work area would silently let the actual on-screen frame — titlebar included —
/// exceed it.
fn points_rect<R: Runtime>(window: &Window<R>) -> Option<Rect> {
    let scale = window.scale_factor().ok()?;
    let position = window.outer_position().ok()?.to_logical::<f64>(scale);
    let size = window.inner_size().ok()?.to_logical::<f64>(scale);
    Some(Rect {
        x: position.x,
        y: position.y,
        width: size.width,
        height: size.height,
    })
}

/// The window's current geometry in points ([`points_rect`]), or `None` when it must not be
/// recorded.
///
/// Fullscreen is the load-bearing guard: macOS reports a fullscreen or split-view window's frame
/// as the *tile*, and tao sets its fullscreen state in `windowWillEnterFullScreen` — before the
/// resize events land — so checking here catches the tile geometry at every write path, not just
/// at exit. Persisting it would reopen the window as an ordinary window the size of the tile.
///
/// Note macOS Sequoia's drag-to-edge window *tiling* is a different thing from this guard: tiling
/// isn't a fullscreen space (classic Split View is), so a tiled window's bounds are ordinary window
/// bounds and are correctly still recorded here — only a genuine fullscreen/split-view space skips
/// the snapshot.
///
/// Both queries fail closed (`unwrap_or(true)`), not open: a query error is treated as "assume
/// fullscreen/minimized, skip the snapshot" rather than "assume neither, record it". The two
/// failure costs are asymmetric — skipping a snapshot on a query error costs a slightly stale rect;
/// recording one while genuinely fullscreen persists the tile geometry, which is the exact bug this
/// guard exists to prevent. Given that asymmetry, failing closed is the only defensible default.
fn snapshot<R: Runtime>(window: &Window<R>) -> Option<Rect> {
    if window.is_fullscreen().unwrap_or(true) || window.is_minimized().unwrap_or(true) {
        return None;
    }
    points_rect(window)
}

/// Choose the size to restore a saved rect at, given the work area (if any) it will land on.
/// Both `restore` branches route through here — the branch that found an overlapping monitor and
/// the branch that fell back to the primary one — so the floor/clamp precedence can't diverge
/// between them.
///
/// - With a work area, clamp to it: `clamp_to_work_area` already applies the `MIN_DIM` floor
///   *before* the work-area cap, so the headline guarantee (never larger than the work area) holds
///   even on a screen narrower than `MIN_DIM`. Applying `.max(MIN_DIM)` again afterwards would
///   undo that ordering and could grow the result back past the work area.
/// - With no work area at all (no monitor could be resolved), there's nothing to clamp against, so
///   only the `MIN_DIM` floor applies and the stored size is otherwise trusted as-is.
fn fit_restored_size(saved: Rect, work: Option<Rect>) -> Rect {
    match work {
        Some(work) => clamp_to_work_area(saved, work),
        None => Rect {
            width: saved.width.max(MIN_DIM),
            height: saved.height.max(MIN_DIM),
            ..saved
        },
    }
}

/// Apply a saved size at the window's own origin, clamped to the monitor it was built on (the
/// primary when that can't be resolved). Returns the rect it applied.
fn restore_size<R: Runtime>(window: &Window<R>, saved: Rect) -> Rect {
    let current = points_rect(window).unwrap_or(saved);
    let work = window
        .current_monitor()
        .ok()
        .flatten()
        .or_else(|| window.primary_monitor().ok().flatten())
        .map(|m| work_area_points(&m));
    let fitted = restored(saved, current, true, work);
    // Same monitor throughout, so size-then-move has no cross-screen constraint to dodge; the
    // move applies only when the clamp slid the window back inside its work area.
    let _ = window.set_size(LogicalSize::new(fitted.width, fitted.height));
    if fitted.x != current.x || fitted.y != current.y {
        let _ = window.set_position(LogicalPosition::new(fitted.x, fitted.y));
    }
    fitted
}

/// Apply a saved rect, clamped to whichever monitor it most overlaps.
///
/// `LogicalSize`/`LogicalPosition` pass through tao unscaled (`dpi`'s
/// `Position::Logical(p) => p.cast()`), so no scale factor is consulted anywhere on this path.
/// Returns the rect it applied (position ignored by the caller when the display was gone).
fn restore<R: Runtime>(window: &Window<R>, saved: Rect) -> Rect {
    let work_areas: Vec<Rect> = window
        .available_monitors()
        .unwrap_or_default()
        .iter()
        .map(work_area_points)
        .collect();

    match pick_monitor(saved, &work_areas) {
        Some(i) => {
            let fitted = restored(saved, saved, false, Some(work_areas[i]));
            // Move, then size, then move again — never just size-then-move. `fitted` is clamped to
            // the work area the window is *headed to*, but at this point it still sits at its
            // creation-time position (none of the three apps pass `.position()`/`.center()`, so tao
            // places it on the main display by default). `NSWindow.setContentSize:` routes through
            // `setFrame:display:`, which runs `constrainFrameRect:toScreen:` against whatever screen
            // the window currently occupies — so applying the fitted size before the window has
            // moved lets AppKit constrain it against the *wrong* monitor (e.g. a rect saved on a
            // large external display gets its height cut to fit a smaller built-in one). The window
            // then moves to the right monitor already the wrong size, and the resulting `Resized`
            // event caches that shrunken size — making the corruption stick through the next quit.
            // The first move gets the window onto the right screen before any size is applied; the
            // second absorbs whatever `constrainFrameRect:toScreen:` did while the window still had
            // its creation size. The extra call is free — don't "simplify" this back to two calls.
            let _ = window.set_position(LogicalPosition::new(fitted.x, fitted.y));
            let _ = window.set_size(LogicalSize::new(fitted.width, fitted.height));
            let _ = window.set_position(LogicalPosition::new(fitted.x, fitted.y));
            fitted
        }
        None => {
            // The display this window was saved on is gone. Keep the size — still clamped, against
            // the primary monitor, so a stale rect can't outgrow the screen — and drop the
            // position so macOS places the window somewhere reachable. If the primary monitor
            // can't be resolved either, fall back to any known work area rather than leaving the
            // size unbounded — a monitor is available to clamp against in that case, since
            // `work_areas` came from the same `available_monitors()` call that found no overlap.
            //
            // No `set_position` call here, so the move-then-size-then-move dance above doesn't
            // apply: the window never leaves the screen it's already on (normally the main
            // display, where tao placed it at creation), and the size is clamped against that same
            // screen's — or the primary's — work area, so there's no cross-monitor constraint for
            // AppKit to silently apply.
            let primary = window
                .primary_monitor()
                .ok()
                .flatten()
                .map(|m| work_area_points(&m))
                .or_else(|| work_areas.first().copied());
            let fitted = fit_restored_size(saved, primary);
            let _ = window.set_size(LogicalSize::new(fitted.width, fitted.height));
            fitted
        }
    }
}

/// Whether two rects have the same size to within sub-point rounding, ignoring position.
fn same_size(a: Rect, b: Rect) -> bool {
    (a.width - b.width).abs() < 0.5 && (a.height - b.height).abs() < 0.5
}

/// Re-snapshot every live window into the cache and write it out.
fn flush<R: Runtime>(app: &AppHandle<R>) {
    let state = app.state::<GeometryState>();

    // Collect snapshots *before* taking the cache lock, matching the Moved/Resized handler's
    // shape below: `snapshot` calls Tauri geometry getters that marshal to the main loop under
    // some runtimes/backends. `RunEvent::Exit` is delivered on the main loop, so those getters
    // run inline today and holding the lock across them wouldn't deadlock — but it's the same
    // shape the consuming apps document as a live footgun elsewhere, and it's one refactor (a
    // periodic save, a save-on-window-close, an async wrapper) from being reachable off-main. Stay
    // out of that trap by construction rather than by remembering not to hit it.
    let fresh: Vec<(String, Rect)> = app
        .windows()
        .into_iter()
        .filter_map(|(label, window)| snapshot(&window).map(|rect| (label, rect)))
        .collect();

    let payload = {
        let mut recorder = state.recorder();
        recorder.flush(fresh);
        encode(&recorder.cache)
    };

    let lost = |what: &str, e: &dyn std::fmt::Display| {
        crate::trace(&format!(
            "window geometry not saved ({what}): sizes and positions reset next launch: {e}"
        ));
    };
    let dir = match app.path().app_config_dir() {
        Ok(dir) => dir,
        Err(e) => return lost("no config dir", &e),
    };
    if let Err(e) = std::fs::create_dir_all(&dir) {
        return lost(&dir.display().to_string(), &e);
    }
    // Atomic: a kill mid-write leaves the previous store, not a partial one decode() discards whole.
    let tmp = dir.join(format!("{}.tmp", state.filename));
    let to = dir.join(&state.filename);
    if let Err(e) = std::fs::write(&tmp, payload).and_then(|()| std::fs::rename(&tmp, &to)) {
        lost(&to.display().to_string(), &e);
    }
}

/// Build the geometry plugin. `filename` comes from [`geometry_filename`]; `skip_labels` are an
/// app's own transient windows (the home surface and window form are excluded structurally — see
/// [`structurally_excluded`], which also records why a detached-tab window is not). Every other
/// window persists its bounds under its own label.
pub fn plugin<R: Runtime>(filename: String, skip_labels: &[&str]) -> TauriPlugin<R> {
    build(filename, Box::new(skip_list(skip_labels)))
}

/// Build the geometry plugin with the app's own label → [`Persist`] mapping, for an app whose
/// windows are not one-label-one-rect: e.g. pop-outs that share one remembered size per kind.
pub fn plugin_keyed<R: Runtime>(filename: String, persist: fn(&str) -> Persist) -> TauriPlugin<R> {
    build(filename, Box::new(persist))
}

fn build<R: Runtime>(filename: String, persist: Box<PersistFn>) -> TauriPlugin<R> {
    let mut persist = Some(persist);
    tauri::plugin::Builder::new("shell-geometry")
        .setup(move |app, _api| {
            let cache = app
                .path()
                .app_config_dir()
                .ok()
                .and_then(|dir| std::fs::read(dir.join(&filename)).ok())
                .map(|bytes| decode(&bytes))
                .unwrap_or_default();
            app.manage(GeometryState {
                filename: filename.clone(),
                recorder: Mutex::new(Recorder::new(
                    persist.take().expect("the geometry plugin is set up once"),
                    cache,
                )),
            });
            Ok(())
        })
        // Every window passes through here, whichever way the app registers this plugin, so it is
        // also where a window built hidden by `spaces::ShellWindow` is shown: after its bounds are
        // restored, so it never appears at the default size first.
        .on_window_ready(|window| {
            track(&window);
            crate::spaces::show(&window);
        })
        .on_event(|app, event| {
            if matches!(event, RunEvent::Exit) {
                flush(app);
            }
        })
        .build()
}

/// Restores `window`'s saved bounds and records its later moves, unless its [`Persist`] is
/// [`Persist::Skip`].
fn track<R: Runtime>(window: &tauri::Window<R>) {
    let label = window.label().to_string();
    let state = window.state::<GeometryState>();
    let (persist, saved) = state.recorder().ready(&label);
    if persist == Persist::Skip {
        return;
    }
    // The restore runs outside the lock: its Tauri calls marshal to the main loop.
    let before = saved.and_then(|_| snapshot(window));
    let fitted = saved.map(|rect| match persist {
        Persist::SizeOnly(_) => restore_size(window, rect),
        _ => restore(window, rect),
    });
    state.recorder().arm(&label, before, fitted);

    // Snapshot on move/resize so a window's bounds survive even when the window itself is
    // closed mid-session: by the time `flush` runs on `RunEvent::Exit`, a closed window is
    // gone from `app.windows()`, so without this event-driven cache its bounds would be
    // lost entirely rather than merely stale. That is not a nicety for a detached-tab
    // window — closing it IS how a popped-out tab redocks, so it is the *normal* path, and
    // this handler is the only reason its remembered size survives at all.
    // (The cache is memory-only and the exit-time
    // flush is the only write to disk, so this does *not* protect against an abnormal exit
    // or crash — only against a window closing before a normal one.)
    let tracked = window.clone();
    window.on_window_event(move |event| {
        let state = tracked.state::<GeometryState>();
        match event {
            WindowEvent::Destroyed => state.recorder().destroyed(tracked.label()),
            WindowEvent::Moved(_) | WindowEvent::Resized(_) => {
                // Snapshot before taking the lock, as `flush` does.
                if let Some(rect) = snapshot(&tracked) {
                    state.recorder().moved(tracked.label(), rect);
                }
            }
            _ => {}
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    /// The reference failure, from the real machine: a window whose stored rect was
    /// 3380 x 2578 must not come back larger than the 3840 x 2129 work area it lands on.
    #[test]
    fn clamp_never_exceeds_the_work_area() {
        let work = rect(3840.0, 31.0, 3840.0, 2129.0);
        let out = clamp_to_work_area(rect(4975.0, 375.0, 3380.0, 2578.0), work);
        assert!(
            out.width <= work.width,
            "width {} > {}",
            out.width,
            work.width
        );
        assert!(
            out.height <= work.height,
            "height {} > {}",
            out.height,
            work.height
        );
        assert!(out.x >= work.x);
        assert!(out.y >= work.y);
        assert!(out.right() <= work.right() + f64::EPSILON);
        assert!(out.bottom() <= work.bottom() + f64::EPSILON);
    }

    #[test]
    fn clamp_leaves_a_fitting_rect_untouched() {
        let work = rect(-2056.0, 0.0, 2056.0, 1291.0);
        let saved = rect(-1325.0, 38.0, 690.0, 900.0);
        assert_eq!(clamp_to_work_area(saved, work), saved);
    }

    #[test]
    fn clamp_floors_a_degenerate_size() {
        let work = rect(0.0, 0.0, 3840.0, 2129.0);
        let out = clamp_to_work_area(rect(0.0, 0.0, 0.0, 0.0), work);
        assert_eq!(out.width, MIN_DIM);
        assert_eq!(out.height, MIN_DIM);
    }

    /// The work-area cap wins over the MIN_DIM floor: a work area narrower than MIN_DIM (200pt)
    /// in one axis must still bound the result, never the reverse. Unreachable on any real
    /// display, but the headline guarantee — never larger than the work area — must hold for all
    /// inputs, not just plausible ones.
    #[test]
    fn clamp_never_exceeds_a_work_area_smaller_than_min_dim() {
        let work = rect(0.0, 0.0, 100.0, 100.0);
        let out = clamp_to_work_area(rect(0.0, 0.0, 500.0, 500.0), work);
        assert!(
            out.width <= work.width,
            "width {} > {}",
            out.width,
            work.width
        );
        assert!(
            out.height <= work.height,
            "height {} > {}",
            out.height,
            work.height
        );
    }

    #[test]
    fn pick_monitor_takes_the_greatest_overlap() {
        let screens = [
            rect(0.0, 0.0, 3840.0, 2129.0),
            rect(-2056.0, 0.0, 2056.0, 1291.0),
        ];
        assert_eq!(
            pick_monitor(rect(-1800.0, 100.0, 1000.0, 800.0), &screens),
            Some(1)
        );
        assert_eq!(
            pick_monitor(rect(200.0, 100.0, 1000.0, 800.0), &screens),
            Some(0)
        );
    }

    #[test]
    fn pick_monitor_is_none_when_nothing_overlaps() {
        let screens = [rect(0.0, 0.0, 3840.0, 2129.0)];
        assert_eq!(
            pick_monitor(rect(-9000.0, -9000.0, 800.0, 600.0), &screens),
            None
        );
    }

    /// With a work area, `fit_restored_size` clamps into it — the branch that found an
    /// overlapping (or primary) monitor. Asserts the concrete expected `Rect`, not a delegation
    /// to `clamp_to_work_area` (which would only fail if extra logic were later added here).
    #[test]
    fn fit_restored_size_clamps_when_a_work_area_is_given() {
        let work = rect(0.0, 0.0, 3840.0, 2129.0);
        let saved = rect(4975.0, 375.0, 3380.0, 2578.0);
        assert_eq!(
            fit_restored_size(saved, Some(work)),
            rect(460.0, 0.0, 3380.0, 2129.0)
        );
    }

    /// A work area narrower than `MIN_DIM` must still bound the result — the cap always wins over
    /// the floor, even through the extra layer of indirection this helper adds. Distinct rect
    /// values from `clamp_never_exceeds_a_work_area_smaller_than_min_dim` so this isn't a
    /// same-inputs duplicate of that test one delegation layer away.
    #[test]
    fn fit_restored_size_never_exceeds_a_work_area_smaller_than_min_dim() {
        let work = rect(0.0, 0.0, 150.0, 80.0);
        let out = fit_restored_size(rect(10.0, 10.0, 900.0, 600.0), Some(work));
        assert!(out.width <= work.width);
        assert!(out.height <= work.height);
    }

    /// With no work area at all (primary monitor unresolvable), there is nothing to clamp
    /// against: only the `MIN_DIM` floor applies, and a size already above it passes through
    /// unclamped — the no-primary-monitor arm, which applies the stored size with no bound.
    #[test]
    fn fit_restored_size_only_floors_when_no_work_area() {
        let saved = rect(10.0, 20.0, 6000.0, 5000.0);
        let out = fit_restored_size(saved, None);
        assert_eq!(out.width, 6000.0);
        assert_eq!(out.height, 5000.0);

        let degenerate = rect(0.0, 0.0, 0.0, 0.0);
        let out = fit_restored_size(degenerate, None);
        assert_eq!(out.width, MIN_DIM);
        assert_eq!(out.height, MIN_DIM);
    }

    /// The restore gate skips snapshots still at the creation size, which the handler reads while
    /// tao's async resize is pending (position may already have moved).
    #[test]
    fn same_size_ignores_position_and_subpoint_rounding() {
        assert!(same_size(
            rect(0.0, 40.0, 1500.0, 1000.0),
            rect(300.0, 200.0, 1500.2, 999.9)
        ));
        assert!(!same_size(
            rect(300.0, 200.0, 1500.0, 1000.0),
            rect(300.0, 200.0, 900.0, 650.0)
        ));
    }

    #[test]
    fn store_round_trips() {
        let mut windows = HashMap::new();
        windows.insert("wabc".to_string(), rect(-1325.0, 870.0, 1690.0, 1289.0));
        assert_eq!(decode(&encode(&windows)), windows);
    }

    #[test]
    fn store_discards_an_unrecognised_version() {
        let json = br#"{"version":999,"windows":{"w":{"x":1.0,"y":2.0,"width":3.0,"height":4.0}}}"#;
        assert!(decode(json).is_empty());
    }

    #[test]
    fn store_discards_garbage() {
        assert!(decode(b"not json").is_empty());
        assert!(decode(b"").is_empty());
    }

    #[test]
    fn geometry_filename_is_stable_and_uses_the_new_stem() {
        let p = Path::new("/no/such/config.toml");
        let name = geometry_filename(p);
        assert_eq!(name, geometry_filename(p));
        assert!(name.starts_with(".window-geometry-"));
        assert!(name.ends_with(".json"));
    }

    #[test]
    fn config_scoped_filename_shares_the_hash_across_stems() {
        let p = Path::new("/no/such/config.toml");
        let geo = geometry_filename(p);
        let other = config_scoped_filename("session", p);
        assert!(other.starts_with(".session-"));
        assert_eq!(
            geo.strip_prefix(".window-geometry"),
            other.strip_prefix(".session")
        );
    }

    #[test]
    fn fnv1a_64_matches_known_vectors() {
        assert_eq!(fnv1a_64(b""), 0xcbf2_9ce4_8422_2325);
        assert_eq!(fnv1a_64(b"a"), 0xaf63_dc4c_8601_ec8c);
        assert_eq!(fnv1a_64(b"foobar"), 0x8594_4171_f739_67e8);
    }

    /// A renamed window keeps its live label but must save, and next launch restore, under the
    /// label it will then hold: the stored rect moves, and later records follow the alias.
    #[test]
    fn geometry_persist_as_saves_under_the_new_key() {
        let mut cache = HashMap::from([("work".to_string(), rect(1.0, 2.0, 300.0, 400.0))]);
        let mut aliases = HashMap::new();
        rekey(&mut cache, &mut aliases, "work", "job", true);
        assert_eq!(cache.get("job"), Some(&rect(1.0, 2.0, 300.0, 400.0)));
        assert!(!cache.contains_key("work"));

        let persist = resolve(&skip_list(&[]), &aliases, "work");
        record(&mut cache, &persist, rect(5.0, 6.0, 700.0, 800.0));
        assert_eq!(cache.get("job"), Some(&rect(5.0, 6.0, 700.0, 800.0)));
        assert!(!cache.contains_key("work"));

        // A second rename follows the alias, not the stale live label.
        rekey(&mut cache, &mut aliases, "work", "gig", true);
        assert_eq!(cache.get("gig"), Some(&rect(5.0, 6.0, 700.0, 800.0)));
        assert!(!cache.contains_key("job"));

        // A closed window has no live label to alias: only its stored rect moves.
        let mut cache = HashMap::from([("side".to_string(), rect(0.0, 0.0, 300.0, 300.0))]);
        let mut aliases = HashMap::new();
        rekey(&mut cache, &mut aliases, "side", "aside", false);
        assert!(cache.contains_key("aside") && aliases.is_empty());
    }

    /// The one behavioural rule `structurally_excluded` and `skip_list` enforce (home and
    /// caller-skip windows never persist bounds, every other window does) is exactly the kind of
    /// thing a future refactor could silently invert with no error, just wrong windows restored
    /// next launch.
    ///
    /// The detached case is asserted in the *negative* on purpose: a popped-out tab window
    /// persists its size and position like any other window, keyed by its deterministic
    /// `shell-detach:<token>` label. Re-adding it to the exclusion is the regression this
    /// assertion exists to fail on.
    #[test]
    fn exclusion_covers_home_and_the_skip_list_but_not_an_ordinary_or_detached_window() {
        let persist = skip_list(&["sidebar"]);
        let aliases = HashMap::new();
        let skipped = |label: &str| resolve(&persist, &aliases, label) == Persist::Skip;
        #[cfg(feature = "runtime")]
        {
            assert!(skipped(crate::home::HOME_LABEL));
            assert!(skipped(crate::windows::form::FORM_LABEL));
        }
        assert!(skipped("sidebar"));
        assert!(!skipped("main"));
        assert!(!skipped("shell-detach:abc123"));
    }

    /// Pop-outs keyed by kind: every `draft-*` window shares one stored size.
    fn drafts_by_kind(label: &str) -> Persist {
        match label {
            "gone" => Persist::Skip,
            l if l.starts_with("draft-") => Persist::SizeOnly("draft".to_string()),
            l => Persist::Bounds(l.to_string()),
        }
    }

    #[test]
    fn keyed_record_lands_under_key() {
        let aliases = HashMap::new();
        let draft = Persist::SizeOnly("draft".to_string());
        assert_eq!(resolve(&drafts_by_kind, &aliases, "draft-1"), draft);
        assert_eq!(resolve(&drafts_by_kind, &aliases, "draft-2"), draft);
        assert_eq!(
            resolve(&drafts_by_kind, &aliases, "main"),
            Persist::Bounds("main".to_string())
        );
    }

    #[test]
    fn an_alias_overrides_the_mapped_key() {
        let aliases = HashMap::from([("work".to_string(), "job".to_string())]);
        assert_eq!(
            resolve(&drafts_by_kind, &aliases, "work"),
            Persist::Bounds("job".to_string())
        );
    }

    /// Several live windows share a `SizeOnly` key; at exit, recording each would let whichever
    /// the map yields last overwrite the size the user last set.
    #[test]
    fn the_exit_flush_records_bounds_but_not_shared_sizes() {
        assert!(flushes(&Persist::Bounds("main".to_string())));
        assert!(!flushes(&Persist::SizeOnly("draft".to_string())));
        assert!(!flushes(&Persist::Skip));
    }

    #[test]
    fn skip_never_records() {
        assert_eq!(
            resolve(&drafts_by_kind, &HashMap::new(), "gone"),
            Persist::Skip
        );
    }

    #[test]
    fn size_only_restore_keeps_the_current_origin() {
        let work = rect(0.0, 0.0, 1440.0, 900.0);
        let current = rect(100.0, 80.0, 640.0, 560.0);
        assert_eq!(
            restored(rect(900.0, 700.0, 800.0, 600.0), current, true, Some(work)),
            rect(100.0, 80.0, 800.0, 600.0)
        );
        // Too big for the screen it opens on: clamped, slid back inside.
        assert_eq!(
            restored(
                rect(900.0, 700.0, 2000.0, 1200.0),
                current,
                true,
                Some(work)
            ),
            rect(0.0, 0.0, 1440.0, 900.0)
        );
    }

    #[test]
    fn bounds_restore_is_the_clamped_saved_rect() {
        let work = rect(0.0, 0.0, 1440.0, 900.0);
        let saved = rect(900.0, 700.0, 800.0, 600.0);
        assert_eq!(
            restored(saved, rect(100.0, 80.0, 640.0, 560.0), false, Some(work)),
            fit_restored_size(saved, Some(work))
        );
    }
}

#[cfg(test)]
mod recorder_tests {
    use super::*;
    use proptest::prelude::*;

    fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
        Rect {
            x,
            y,
            width,
            height,
        }
    }

    fn by_kind(label: &str) -> Persist {
        match label {
            "gone" => Persist::Skip,
            l if l.starts_with("draft-") => Persist::SizeOnly("draft".to_string()),
            l => Persist::Bounds(l.to_string()),
        }
    }

    fn recorder(cache: &[(&str, Rect)]) -> Recorder {
        Recorder::new(
            Box::new(by_kind),
            cache.iter().map(|(k, r)| (k.to_string(), *r)).collect(),
        )
    }

    /// 06e3c8e / 43919fb: tao's resize lands after the restore's first move, so the events at the
    /// creation size must not overwrite the saved rect.
    #[test]
    fn a_restoring_window_keeps_its_saved_rect_through_the_creation_size_events() {
        let saved = rect(10.0, 20.0, 800.0, 600.0);
        let mut r = recorder(&[("work", saved)]);
        let (persist, got) = r.ready("work");
        assert_eq!(
            (persist, got),
            (Persist::Bounds("work".into()), Some(saved))
        );
        r.arm("work", Some(rect(0.0, 0.0, 400.0, 300.0)), got);

        r.moved("work", rect(10.0, 20.0, 400.0, 300.0));
        assert_eq!(r.cache["work"], saved);
        r.moved("work", rect(10.0, 20.0, 800.0, 600.0));
        assert_eq!(r.cache["work"], saved);
        r.moved("work", rect(10.0, 20.0, 800.0, 600.0));
        assert_eq!(r.cache["work"], saved);
        // The gate is spent: a later move to the creation size is the user's and records.
        r.moved("work", rect(10.0, 20.0, 400.0, 300.0));
        assert_eq!(r.cache["work"], rect(10.0, 20.0, 400.0, 300.0));
    }

    #[derive(Debug, Clone)]
    enum Op {
        Ready {
            label: &'static str,
            before: Rect,
        },
        Moved {
            label: &'static str,
            rect: Rect,
        },
        PersistAs {
            label: &'static str,
            key: &'static str,
        },
        Destroyed {
            label: &'static str,
        },
        Flush {
            rects: Vec<Rect>,
        },
    }

    const LABELS: [&str; 5] = ["work", "side", "draft-1", "draft-2", "gone"];
    const KEYS: [&str; 5] = ["work", "side", "draft", "job", "gig"];

    fn any_rect() -> impl Strategy<Value = Rect> {
        (
            prop::sample::select(vec![0.0, 50.0]),
            prop::sample::select(vec![(400.0, 300.0), (800.0, 600.0), (1000.0, 700.0)]),
        )
            .prop_map(|(xy, (w, h))| rect(xy, xy, w, h))
    }

    fn op() -> impl Strategy<Value = Op> {
        let label = prop::sample::select(LABELS.to_vec());
        prop_oneof![
            (label.clone(), any_rect()).prop_map(|(label, before)| Op::Ready { label, before }),
            (label.clone(), any_rect()).prop_map(|(label, rect)| Op::Moved { label, rect }),
            (label.clone(), prop::sample::select(vec!["job", "gig"]))
                .prop_map(|(label, key)| Op::PersistAs { label, key }),
            label.prop_map(|label| Op::Destroyed { label }),
            prop::collection::vec(any_rect(), LABELS.len()).prop_map(|rects| Op::Flush { rects }),
        ]
    }

    fn saved_cache() -> impl Strategy<Value = Vec<(&'static str, Rect)>> {
        prop::collection::vec(
            (
                prop::sample::select(vec!["work", "side", "draft"]),
                any_rect(),
            ),
            0..3,
        )
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Any order of window events keeps the recorder's invariants: a Skip window writes
        /// nothing, the exit flush leaves shared SizeOnly sizes alone (84aea15), an armed gate
        /// drops creation-size snapshots (06e3c8e), and Destroyed clears the window's alias and
        /// gate.
        #[test]
        fn event_sequences_keep_the_recorder_invariants(
            cache in saved_cache(),
            ops in prop::collection::vec(op(), 1..24),
        ) {
            let mut r = recorder(&cache);
            let mut live: HashSet<&str> = HashSet::new();
            for op in ops {
                let before_cache = r.cache.clone();
                match op {
                    Op::Ready { label, before } => {
                        if !live.insert(label) {
                            continue;
                        }
                        let (persist, saved) = r.ready(label);
                        if persist == Persist::Skip {
                            continue;
                        }
                        r.arm(label, saved.map(|_| before), saved);
                        prop_assert_eq!(&r.cache, &before_cache, "ready writes nothing");
                        if let Some(gate) = r.gates.get(label) {
                            prop_assert!(!same_size(*gate, saved.unwrap()));
                        }
                    }
                    Op::Moved { label, rect } => {
                        if !live.contains(label) {
                            continue;
                        }
                        let gate = r.gates.get(label).copied();
                        let persist = r.resolve(label);
                        r.moved(label, rect);
                        match (gate, &persist) {
                            (Some(g), _) if same_size(g, rect) => {
                                prop_assert_eq!(&r.cache, &before_cache, "gated snapshot recorded");
                                prop_assert_eq!(r.gates.get(label), Some(&g));
                            }
                            (_, Persist::Skip) => prop_assert_eq!(&r.cache, &before_cache),
                            (_, Persist::Bounds(k) | Persist::SizeOnly(k)) => {
                                prop_assert_eq!(r.cache.get(k), Some(&rect));
                                prop_assert!(!r.gates.contains_key(label));
                            }
                        }
                    }
                    Op::PersistAs { label, key } => {
                        r.persist_as(label, key, live.contains(label));
                    }
                    Op::Destroyed { label } => {
                        live.remove(label);
                        r.destroyed(label);
                        prop_assert!(!r.aliases.contains_key(label));
                        prop_assert!(!r.gates.contains_key(label));
                    }
                    Op::Flush { rects } => {
                        let fresh = LABELS
                            .iter()
                            .zip(rects)
                            .filter(|(l, _)| live.contains(*l))
                            .map(|(l, rect)| (l.to_string(), rect))
                            .collect();
                        r.flush(fresh);
                        prop_assert_eq!(r.cache.get("draft"), before_cache.get("draft"));
                    }
                }
                for k in r.cache.keys() {
                    prop_assert!(KEYS.contains(&k.as_str()), "{k:?} written");
                }
            }
        }
    }
}
