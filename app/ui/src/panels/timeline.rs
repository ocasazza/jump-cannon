//! Timeline panel — Dioxus port of crates/graph-renderer/src/ui/sections/timeline.rs.
//!
//! Buffer + scrub the running simulation's position history. The live sim's
//! node positions are captured into a bounded delta-compressed ring
//! (`panel_kit_core::widgets::frame_ring::FrameRing`); this panel is the scrub
//! surface over that buffer:
//!
//! * a PLAY / PAUSE toggle (Live ↔ Paused),
//! * STEP-BACK / STEP-FORWARD buttons (one buffered frame at a time, paused),
//! * a scrub SLIDER over the buffered frame range,
//! * a frame-index + buffer-depth + memory readout,
//! * the capture knobs (ring depth, capture stride).
//!
//! The egui app fed the ring from `App::tick_timeline` every rendered frame.
//! There is no per-frame App hook in the Dioxus shell, so this module owns the
//! tick itself: a `spawn_forever` ticker (armed by `appstate::ensure_init`
//! from whichever panel renders first, then alive for the page) captures
//! `positions_cpu()` from the render host while live and
//! re-pushes the scrubbed frame through `GraphPipelines::set_positions` while
//! paused — the same hold-against-the-running-sim semantics as the egui app.
//!
//! Panel-local state lives in `GlobalSignal`s inside this module (not on
//! `crate::Ctx`); the capture knobs (depth, stride) persist to localStorage
//! under `jc_timeline_v1` and round-trip through `crate::appstate` exports /
//! share links / presets, like their serde round-trip on the egui
//! `TimelineState`. The scrub position is session-only, exactly like the
//! egui `#[serde(skip)]` fields.

use std::cell::{Cell, RefCell};

use dioxus::prelude::*;
use gloo_storage::{LocalStorage, Storage};
use panel_kit_core::widgets::frame_ring::FrameRing;
use serde::{Deserialize, Serialize};

use crate::Ctx;

// The delta-compressed frame ring lives in panel-kit-core (`FrameRing`).

/// Playback state for the scrub UI. Session-only — never persisted (a
/// paused-at-frame-N position is meaningless once the ring is gone).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScrubState {
    /// Following the live sim: new frames append and the canvas shows the
    /// newest; the slider tracks the head.
    Live,
    /// Paused at buffered frame `idx`. Capture stops (the visible history is
    /// frozen for scrubbing) and the canvas shows `idx`.
    Paused { idx: usize },
}

// --- panel state ----------------------------------------------------------------

/// localStorage key for the persisted capture knobs.
const STORE_KEY: &str = "jc_timeline_v1";

/// Persisted capture knobs — the user PARAMETERS that round-tripped via serde
/// on the egui `TimelineState` (depth, stride). Scrub state is session-only.
/// `pub(crate)`: this is also `crate::appstate`'s `timeline` field, so the
/// knobs round-trip through AppState exports / share links / presets exactly
/// like the egui `TimelineState` (same serde names: `depth`, `stride`).
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub(crate) struct PersistedKnobs {
    depth: usize,
    stride: usize,
}

impl Default for PersistedKnobs {
    fn default() -> Self {
        // Same defaults as the egui `TimelineState`.
        PersistedKnobs {
            depth: 300,
            stride: 1,
        }
    }
}

fn load_knobs() -> PersistedKnobs {
    LocalStorage::get(STORE_KEY).unwrap_or_default()
}

fn save_knobs() {
    let _ = LocalStorage::set(
        STORE_KEY,
        PersistedKnobs {
            depth: *DEPTH.peek(),
            stride: *STRIDE.peek(),
        },
    );
}

/// AppState round-trip seam (`crate::appstate`): the live capture knobs.
pub(crate) fn state_snapshot() -> PersistedKnobs {
    PersistedKnobs {
        depth: *DEPTH.read(),
        stride: *STRIDE.read(),
    }
}

/// AppState round-trip seam: write imported knobs straight to localStorage;
/// the apply path's reload re-seeds the signals (and the ring's depth
/// reconciles on the next tick).
pub(crate) fn state_restore(k: &PersistedKnobs) {
    let _ = LocalStorage::set(STORE_KEY, k);
}

/// Max retained frames in the ring (memory ↔ scrub history trade).
static DEPTH: GlobalSignal<usize> = Signal::global(|| load_knobs().depth);
/// Capture every `stride`-th ticker frame. `1` = every frame.
static STRIDE: GlobalSignal<usize> = Signal::global(|| load_knobs().stride);
/// Live playback / scrub position.
static SCRUB: GlobalSignal<ScrubState> = Signal::global(|| ScrubState::Live);
/// Mirror of the ring's frame count, written by the ticker so the section can
/// size the scrub slider (the egui `buffered_len` mirror).
static BUFFERED_LEN: GlobalSignal<usize> = Signal::global(|| 0);
/// Mirror of the ring's approximate byte budget, for the readout.
static BUFFERED_BYTES: GlobalSignal<usize> = Signal::global(|| 0);

thread_local! {
    // The ring is big, session-scoped data — it lives outside the signal
    // graph (mirrors the egui split: ring on `App`, mirrors on `AppState`).
    // The keyframe cadence (8) matches the egui App's ring construction.
    static RING: RefCell<FrameRing> = RefCell::new(FrameRing::new(300, 8));
    // Frame counter for the capture stride.
    static CAPTURE_IDX: Cell<u64> = const { Cell::new(0) };
    // Last (depth, stride) pushed into the ring, so a knob change reconciles.
    static PREV_KNOBS: Cell<Option<(usize, usize)>> = const { Cell::new(None) };
    // Last-seen positions version; skip capture + push when unchanged.
    static LAST_POS_VER: Cell<u64> = const { Cell::new(0) };
    // One-shot: a step/play/slider control fired — push a fresh seek to the
    // GPU even if the index didn't change. Set by the controls, cleared by
    // the ticker (the egui `seek_dirty` flag).
    static SEEK_DIRTY: Cell<bool> = const { Cell::new(false) };
    static TICKER_STARTED: Cell<bool> = const { Cell::new(false) };
}

/// A frame index only has meaning within one graph session. Clear eagerly on
/// replacement even when the new graph has the same number of nodes.
pub(crate) fn reset_for_graph_session() {
    RING.with(|r| r.borrow_mut().clear());
    CAPTURE_IDX.with(|c| c.set(0));
    LAST_POS_VER.with(|c| c.set(0));
    SEEK_DIRTY.with(|c| c.set(false));
    *SCRUB.write() = ScrubState::Live;
    *BUFFERED_LEN.write() = 0;
    *BUFFERED_BYTES.write() = 0;
}

/// Logical index the scrub UI points at: the paused frame when paused, else
/// the head (newest buffered frame). Untracked — for handlers + the ticker.
fn current_idx() -> usize {
    match *SCRUB.peek() {
        ScrubState::Paused { idx } => idx,
        ScrubState::Live => BUFFERED_LEN.peek().saturating_sub(1),
    }
}

/// Pause at `idx`, clamped to the buffered range, and flag a seek.
fn pause_at(idx: usize) {
    let max = BUFFERED_LEN.peek().saturating_sub(1);
    *SCRUB.write() = ScrubState::Paused { idx: idx.min(max) };
    SEEK_DIRTY.with(|c| c.set(true));
}

/// Resume live playback.
fn resume_live() {
    *SCRUB.write() = ScrubState::Live;
    SEEK_DIRTY.with(|c| c.set(true));
}

pub(crate) fn history_mode_label() -> &'static str {
    match *SCRUB.peek() {
        ScrubState::Live => "capturing displayed positions",
        ScrubState::Paused { .. } => "scrubbing frozen buffer",
    }
}

// --- ticker (port of App::tick_timeline) ------------------------------------------

/// Start the capture/scrub ticker once, on the root scope so it outlives the
/// panel (capture keeps buffering while the panel is minimized, like the egui
/// App). ~16ms cadence approximates the egui per-rendered-frame tick.
/// `pub(crate)`: `appstate::ensure_init` arms it from the FIRST panel that
/// renders (Nodes is open in the default layout), so capture effectively
/// starts at launch like the egui App — not on this panel's first mount.
///
/// PARITY GAP: capture cadence is a ~16ms timer, not the renderer's frame
/// clock — `stride` counts ticker ticks, so on non-60Hz displays or under
/// load the buffered time window differs slightly from the egui
/// per-rendered-frame capture.
pub(crate) fn ensure_ticker() {
    if TICKER_STARTED.with(|t| t.replace(true)) {
        return;
    }
    spawn_forever(async move {
        loop {
            tick();
            gloo_timers::future::TimeoutFuture::new(16).await;
        }
    });
}

/// Ring byte budget: cap on the total stored position bytes (each stored
/// frame — keyframe or delta — holds a full frame's worth of components).
/// Keeps the scrub buffer from OOMing wasm's linear memory at large graphs
/// while leaving small-graph scrub depth untouched.
const RING_BYTE_BUDGET: usize = 256 * 1024 * 1024;
/// Lower bound on the effective (budgeted) ring depth.
const MIN_EFFECTIVE_DEPTH: usize = 8;
/// Upper bound on the effective (budgeted) ring depth — the egui default.
const MAX_EFFECTIVE_DEPTH: usize = 300;

/// The requested ring depth reconciled with the byte budget: `per_frame_bytes`
/// is the cost of one stored frame, so the retained frame count shrinks with
/// per-frame size, clamped to `[MIN_EFFECTIVE_DEPTH, MAX_EFFECTIVE_DEPTH]`.
fn budgeted_depth(requested: usize, per_frame_bytes: usize) -> usize {
    let fit = if per_frame_bytes == 0 {
        MAX_EFFECTIVE_DEPTH
    } else {
        RING_BYTE_BUDGET / per_frame_bytes
    };
    requested
        .min(fit)
        .clamp(MIN_EFFECTIVE_DEPTH, MAX_EFFECTIVE_DEPTH)
}

/// One timeline tick:
///
/// 1. Reconcile the ring's depth with the knobs (a change evicts immediately).
/// 2. While **live**, capture the current CPU positions on the capture stride.
///    While **paused**, do NOT capture — the visible history is frozen so the
///    user can scrub without the incoming stream sliding it out from under
///    them.
/// 3. Mirror the ring's frame count + byte budget into the signals.
/// 4. While **paused**, re-push the selected buffered frame to the GPU every
///    tick: the sim keeps stepping, so `set_positions` both holds the canvas
///    on the scrub frame and re-seeds the layout from it. On resume, push the
///    live head once so the canvas snaps back to "now".
fn tick() {
    let depth = (*DEPTH.peek()).max(1);
    let stride = (*STRIDE.peek()).max(1);

    RING.with(|r| {
        let mut ring = r.borrow_mut();

        if PREV_KNOBS.with(|k| k.get()) != Some((depth, stride)) {
            ring.set_depth(depth);
            PREV_KNOBS.with(|k| k.set(Some((depth, stride))));
        }

        // Equivalent of the egui `loaded_into_gpu` gate: no host (canvas not
        // mounted yet) or no buffers — just keep the mirrors honest.
        let (loaded, components) = crate::render::inspect_host(|h| {
            (h.pipes.is_loaded(), h.pipes.positions_cpu().len())
        })
        .unwrap_or((false, 0));
        if !loaded {
            mirror(&ring);
            return;
        }

        // Reconcile the ring with its byte budget. One stored frame
        // (keyframe or delta) costs `components * 4` bytes, and at large
        // graphs the requested depth can push the ring past wasm's 4 GiB
        // linear memory (300 frames × 14.9 MB ≈ 4.5 GB at 1.24M nodes) and
        // OOM the module; the budget shrinks the retained frame count with
        // per-frame size while small graphs keep the requested depth.
        let effective = budgeted_depth(depth, components.saturating_mul(4));
        if ring.depth() != effective {
            ring.set_depth(effective);
        }

        let paused = matches!(*SCRUB.peek(), ScrubState::Paused { .. });

        let pos_ver = crate::render::inspect_host(|h| h.pipes.positions_version())
            .unwrap_or(0);
        let ver_changed = pos_ver != LAST_POS_VER.with(Cell::get);

        // Capture from the live CPU position mirror (only while live, and
        // only when positions actually changed — skips the to_vec() alloc).
        if !paused && ver_changed {
            let n = CAPTURE_IDX.with(|c| {
                let n = c.get().wrapping_add(1);
                c.set(n);
                n
            });
            if n % stride as u64 == 0 {
                if let Some(positions) =
                    crate::render::inspect_host(|h| h.pipes.positions_cpu().to_vec())
                {
                    if !positions.is_empty() {
                        ring.push(&positions);
                    }
                }
            }
        } else if !paused {
            // Version unchanged: still bump the capture counter so stride
            // cadence stays consistent.
            CAPTURE_IDX.with(|c| c.set(c.get().wrapping_add(1)));
        }
        LAST_POS_VER.with(|v| v.set(pos_ver));

        mirror(&ring);

        let seek_dirty = SEEK_DIRTY.with(|c| c.replace(false));
        if paused {
            let max = ring.len().saturating_sub(1);
            let idx = current_idx().min(max);
            if ring.len() > 0 {
                if let Some(positions) = ring.get(idx) {
                    push_positions_to_gpu(&positions);
                }
            }
            // Paused path always pushes; the flag is irrelevant.
        } else if seek_dirty {
            // Live: just resumed from a paused scrub — snap the canvas back
            // to the newest buffered frame so the visible state matches the
            // still-running sim instead of the frozen scrub frame.
            if let Some(positions) = ring.latest() {
                push_positions_to_gpu(&positions);
            }
        }
    });
}

/// Mirror buffer stats back for the section UI (write-on-change so the panel
/// doesn't re-render on every settled tick).
fn mirror(ring: &FrameRing) {
    let (len, bytes) = (ring.len(), ring.approx_bytes());
    if *BUFFERED_LEN.peek() != len {
        *BUFFERED_LEN.write() = len;
    }
    if *BUFFERED_BYTES.peek() != bytes {
        *BUFFERED_BYTES.write() = bytes;
    }
}

/// Write an absolute position frame into the live GPU positions buffer via
/// `GraphPipelines::set_positions` (the egui `push_positions_to_gpu`).
fn push_positions_to_gpu(positions: &[f32]) {
    crate::render::with_host(|h| {
        // `set_positions` needs `&Device` + `&Queue` + `&mut pipes` from one
        // `&mut RenderHost`, but the device is only reachable through an
        // accessor that borrows the whole host — so split through a raw
        // pointer. SAFETY: `device` and `pipes`/`queue` are disjoint
        // RenderHost fields; `pipes_and_queue` never touches, moves, or drops
        // the device, and the host itself stays pinned in the render module's
        // thread-local for the duration of this closure.
        let device: *const wgpu::Device = h.device();
        let (pipes, queue) = h.pipes_and_queue();
        if let Err(e) = pipes.set_positions(unsafe { &*device }, queue, positions) {
            tracing::warn!("[timeline] scrub set_positions: {e}");
        }
    });
}

// --- panel UI ---------------------------------------------------------------------

pub fn panel(_ctx: Ctx) -> Element {
    ensure_ticker();
    crate::appstate::ensure_init();

    let len = *BUFFERED_LEN.read();

    if len == 0 {
        return rsx! {
            div { class: "timeline-panel",
                div { class: "tl-hint",
                    "No frames buffered yet. Start a layout / simulation; its position \
                     history streams into the ring and you can scrub it here."
                }
                hr {}
                {knobs()}
            }
        };
    }

    let max_idx = len.saturating_sub(1);
    let scrub = *SCRUB.read();
    let paused = matches!(scrub, ScrubState::Paused { .. });

    // While live the slider tracks the head; dragging it pauses and seeks.
    // While paused it drives the paused index.
    let idx = match scrub {
        ScrubState::Paused { idx } => idx,
        ScrubState::Live => max_idx,
    }
    .min(max_idx);

    let shown = idx;
    let remote = crate::panels::layout::active_is_remote();
    let status = if paused && remote {
        "view frozen · worker still running"
    } else if paused {
        "paused"
    } else {
        "live"
    };
    let bytes = *BUFFERED_BYTES.read();
    let depth = *DEPTH.read();

    rsx! {
        div { class: "timeline-panel",
            // ── Transport controls ──────────────────────────────────────
            div { class: "tl-transport",
                // Play/Pause toggle. Live → "⏸ Pause"; Paused → "▶ Play".
                button {
                    class: "btn",
                    title: if paused {
                        if remote { "Follow the live worker stream again" } else { "Resume live simulation" }
                    } else if remote {
                        "Freeze the displayed history for scrubbing; the remote worker keeps running"
                    } else {
                        "Pause and scrub the buffered history"
                    },
                    onclick: move |_| {
                        if paused {
                            resume_live();
                        } else {
                            // Pause at the current head so the canvas holds
                            // this moment.
                            pause_at(max_idx);
                        }
                    },
                    if paused {
                        if remote { "▶ Follow live" } else { "▶ Play" }
                    } else if remote {
                        "⏸ Freeze view"
                    } else {
                        "⏸ Pause"
                    }
                }
                // Step-back / step-forward only make sense while paused;
                // pressing one while live first pauses at the head, then
                // steps.
                button {
                    class: "btn",
                    title: "Step one buffered frame back",
                    onclick: move |_| {
                        let cur = current_idx();
                        pause_at(cur.saturating_sub(1));
                    },
                    "⏮ Step −"
                }
                button {
                    class: "btn",
                    title: "Step one buffered frame forward",
                    onclick: move |_| {
                        let cur = current_idx();
                        if cur + 1 > max_idx {
                            // Stepping past the head returns to live.
                            resume_live();
                        } else {
                            pause_at(cur + 1);
                        }
                    },
                    "Step + ⏭"
                }
            }

            // ── Scrub slider ────────────────────────────────────────────
            div { class: "tl-row",
                span { class: "tl-label", "Frame" }
                input {
                    r#type: "range",
                    min: "0",
                    max: "{max_idx}",
                    step: "1",
                    value: "{idx}",
                    oninput: move |e| {
                        if let Ok(v) = e.value().parse::<usize>() {
                            pause_at(v);
                        }
                    },
                }
                span { class: "tl-val", "{idx}" }
            }

            // ── Readout ─────────────────────────────────────────────────
            div { class: "tl-readout", "frame {shown} / {max_idx}   ({status})" }
            div { class: "tl-readout",
                { format!("buffer {len} / {depth}   ~{}", human_bytes(bytes)) }
            }

            hr {}
            {knobs()}
        }
    }
}

/// Capture knobs: ring depth + capture stride. Both are user parameters and
/// persist (localStorage `jc_timeline_v1`).
fn knobs() -> Element {
    let depth = *DEPTH.read();
    let stride = *STRIDE.read();
    rsx! {
        div { class: "subgroup", "Capture" }
        div { class: "tl-row",
            span { class: "tl-label", "Depth (frames)" }
            input {
                r#type: "range",
                min: "30",
                max: "1000",
                step: "1",
                value: "{depth}",
                oninput: move |e| {
                    if let Ok(v) = e.value().parse::<usize>() {
                        *DEPTH.write() = v.clamp(30, 1000);
                        save_knobs();
                    }
                },
            }
            span { class: "tl-val", "{depth}" }
        }
        div { class: "tl-row",
            span { class: "tl-label", "Stride (every Nth)" }
            input {
                r#type: "range",
                min: "1",
                max: "30",
                step: "1",
                value: "{stride}",
                oninput: move |e| {
                    if let Ok(v) = e.value().parse::<usize>() {
                        *STRIDE.write() = v.clamp(1, 30);
                        save_knobs();
                    }
                },
            }
            span { class: "tl-val", "{stride}" }
        }
        div { class: "tl-hint",
            "Depth = how many frames the ring keeps; stride = capture every Nth \
             live frame. Raise stride (or lower depth) for large graphs — see the \
             memory budget in the timeline module."
        }
    }
}

/// Compact human-readable byte count for the readout.
fn human_bytes(b: usize) -> String {
    const KB: usize = 1024;
    const MB: usize = 1024 * 1024;
    if b >= MB {
        format!("{:.1} MB", b as f64 / MB as f64)
    } else if b >= KB {
        format!("{:.1} KB", b as f64 / KB as f64)
    } else {
        format!("{b} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn large_frame_shrinks_depth_to_the_byte_budget() {
        // 1.24M nodes × 3 f32 per frame = 14.88 MB; 256 MiB / 14.88 MB ≈ 18.
        assert_eq!(budgeted_depth(300, 1_240_000 * 3 * 4), 18);
    }

    #[test]
    fn small_frame_keeps_the_requested_depth() {
        // 125k nodes × 3 f32 = 1.5 MB; 300 frames fit well inside the budget.
        assert_eq!(budgeted_depth(300, 125_536 * 3 * 4), 178);
        // 10k nodes × 3 f32 = 120 KB; the 300 default survives untouched.
        assert_eq!(budgeted_depth(300, 10_000 * 3 * 4), 300);
    }

    #[test]
    fn requested_depth_below_the_fit_wins() {
        assert_eq!(budgeted_depth(20, 10_000 * 3 * 4), 20);
    }

    #[test]
    fn depth_is_clamped_to_sane_bounds() {
        // An absurd frame size can't take the ring below the floor.
        assert_eq!(budgeted_depth(300, usize::MAX), MIN_EFFECTIVE_DEPTH);
        // An absurd request can't take it past the egui default.
        assert_eq!(budgeted_depth(10_000, 12), MAX_EFFECTIVE_DEPTH);
    }

    #[test]
    fn zero_frame_size_keeps_the_requested_depth() {
        assert_eq!(budgeted_depth(300, 0), 300);
        assert_eq!(budgeted_depth(2, 0), MIN_EFFECTIVE_DEPTH);
    }
}
