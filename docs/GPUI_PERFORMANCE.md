# GPUI rendering and performance

## Where Stonks avoids unnecessary work

- The timeline uses a measured, virtualized list. Image events identify changed URLs (not just exact texture sizes, because the cache can reuse a different size of the same image). Fixed-size avatars can repaint without remeasurement. Layout-changing images invalidate only the measured rows that used the URL. An account change still invalidates the whole image scope.
- The shell builds channel and member sidebar content only for mounted routes, including the visible part of an exit animation. Closed sidebars release their pending image scopes.
- The timeline caches derived author headers, mention labels, and playable-media keys. Cache hits still check the relevant inputs; they avoid rebuilding tables and reclassifying unchanged media. This is a data cache, not retained GPUI paint. A normal `.child(entity)` does not cache the subtree. Consider `Entity::cached` only for a separately invalidated view with definite bounds; test resizing, theme changes, and focus before enabling it.

The work-bound tests in `timeline/image_rows.rs` verify that an unrelated image or a fixed-size avatar requires no row lookup even with 2,000 indexed messages. A URL shared by three rows requires three lookups. These counts are **not** frame-time measurements. For a real comparison, use the same optimized build settings and local dataset on both revisions. Measure frame duration and input-to-frame latency during typing, scrolling long history, and a burst of avatar/attachment completions; record row measurements alongside timings.

## GPUI Kit 0.10.0 → 0.13.0: isolated scroll benchmark

Kit `0.13.0` reduced time per 48-event scroll gesture by **about 20–21%** in a standalone Linux headless WGPU workload. The same virtualized timeline fixture ran against published Kit `0.10.0` / `gpui-pre 0.3.12` and Kit `0.13.0` / `gpui-pre 0.3.16`, with locked dependencies and the same optimized Rust `1.100.1` build settings. The older stack was the local pre-upgrade baseline, not a checkout of the previous public release.

| History | Kit 0.10.0 gesture | Kit 0.13.0 gesture | Draw p95, old → new | Max draw, old → new |
|---|---:|---:|---:|---:|
| 2,000 rows | 33.93–33.97 ms | 26.71–26.99 ms | 0.764–0.769 → 0.598–0.605 ms | 1.220–1.290 → 1.010–1.205 ms |
| 20,000 rows | 34.12–34.16 ms | 27.03–27.28 ms | 0.770–0.773 → 0.603–0.608 ms | 1.199–1.250 → 0.963–1.203 ms |

Ranges cover two sequential runs, baseline/candidate and then candidate/baseline. Gesture time is Criterion's wall-time point estimate; the raw logs include its confidence intervals. Neither stack exceeded the nominal 120 Hz draw budget (8.33 ms). That budget is a synthetic comparison, not display FPS. The workload uses GPUI's event dispatch, variable-height list and headless renderer, but does not link Stonks or its vendored renderer. These results isolate the published stack change; they do **not** quantify the Stonks rendering optimizations above or measure whole-app latency.

To reproduce on the prepared host, run from the local scratch directory `crates/stonks-app/target/kit-render-bench/`. It contains the shared fixture, two locked manifests, runner, and `{baseline,candidate}-{measured,repeat}.log`. These are local artifacts, not tracked source; preserve them before cleaning the target directory.

```sh
python3 bench.py baseline features --offline
python3 bench.py candidate features --offline
python3 bench.py baseline build --offline
python3 bench.py candidate build --offline
python3 bench.py baseline smoke --offline
python3 bench.py candidate smoke --offline
BENCH_MEASUREMENT=wall-time python3 bench.py baseline measure --offline
BENCH_MEASUREMENT=wall-time python3 bench.py candidate measure --offline
```

Repeat the last two commands in reverse order, not in parallel. The graph checks reject `test-support`; the fixture uses `bench-support`. The smoke asserts 48 distinct painted scroll steps, backwards movement, viewport-bounded row creation, and real height differences for wrapped text. The runner bounds each Cargo invocation and requests 20 Criterion samples per size with 3 s warm-up and 8 s measurement. Fixture images and each iteration's starting viewport are prepared outside timing; this is warm scrolling, not startup or image decode. See the scratch `README.md` for build and fixture details.

## Local GPUI/Tauri observations

2026-11-11, running Stonks processes before this shell/composer parity pass.
Read `/proc/<pid>/smaps_rollup`; values are KiB, converted to MiB below.

| Application | Processes included | PSS | RSS |
|---|---|---:|---:|
| Tauri | stonks + WebKitNetworkProcess + two WebKitWebProcesses | 524.6 MiB | 853.7 MiB |
| GPUI debug | stonks-app | 187.2 MiB | 234.0 MiB |

PSS apportions shared pages between processes; summing RSS double-counts
shared mappings. These figures are a point-in-time RAM observation, **not a
feature-equivalent benchmark**. GPUI still lacks much of the composer, voice,
settings and other application behavior. GPU/device allocations are not fully
represented. The new composer was not present in this sample. Do not extrapolate
the difference into a guaranteed release memory, CPU, battery or latency gain.

An eventual comparison must use matching window dimensions, channel history,
images/animation, voice state, warm-up, foreground/background state, and release
builds. Capture idle CPU, scroll/input latency, frame times, startup, memory and
GPU allocations separately.

Architectural benefits for Stonks: native Rust views can call its Rust core
directly, share entities across windows, and consume decoded media without a
webview/JavaScript IPC boundary. GPU rendering provides control over painting;
it does not itself establish faster scrolling or lower power use. Tauri retains
the advantages of mature web controls, browser content and the existing UI.
