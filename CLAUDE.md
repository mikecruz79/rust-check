# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## Project Overview

`file-hasher` is a terminal user interface (TUI) application in Rust that computes and validates SHA256 hashes of files. It features an interactive file browser with real-time progress tracking and a disk-based caching system for hash persistence.

## Build and Development Commands

```bash
# Build and run the application
cargo run

# Check compilation without building
cargo check

# Run tests (if any exist)
cargo test

# Build release binary
cargo build --release

# Format code
cargo fmt

# Run linter
cargo clippy
```

## Architecture

### Single-File Structure

The entire application is contained in `src/main.rs` (~1070 lines). This is intentional for a focused utility, but be aware that:
- All state management, UI, business logic, and caching are intermixed
- Changes to one area may affect multiple concerns

### Core Components

**State Management (`App` struct)**
- Central state machine with three screens: `SelectDir`, `Browse`, `Validating`
- In-memory cache (`BTreeMap<PathBuf, CachedFile>`) for hash lookups
- Validation results stored separately in `results: BTreeMap<PathBuf, ValidationRecord>`
- Background scan state tracked in `scan_state`

**Concurrency Model**
- Uses `std::sync::mpsc` channels for async operations
- Two background thread types:
  1. **Scan thread**: Recursively walks directory tree computing hashes for all files
  2. **Validation thread**: Computes single file hash with progress updates
- Message types: `ScanMsg` (for background scanning) and `ValidationMsg` (for file validation)

**TUI Framework (ratatui)**
- `run_app()` is the main event loop with 80ms tick rate
- `ui()` renders three panels: header (status), body (file list or input), footer (messages + progress gauge)
- Keyboard shortcuts: `↑`/`k` (up), `↓`/`j` (down), `Enter` (open/validate), `Backspace` (parent dir), `Q`/`Esc` (quit), `Ctrl+U` (clear input)

**Caching System**
- Centralized disk cache in `./cache/` directory (relative to binary location)
- Each file gets a JSON cache entry named `{sha256_of_path}.json`
- Cache keys are SHA256 hashes of the full file path
- Cache entries include: path, size, modification time (unix timestamp), hash, error, last_access
- TTL: 7 days (expired entries are deleted on cleanup)
- Max entries: 2000 (LRU eviction based on last_access)
- Cache is preloaded on startup via `preload_cache_index()`
- Cleanup runs periodically (every 250 scanned files)

### Key Flows

**Initial Startup**
1. User enters directory path (or presses Enter for current dir)
2. `normalize_dir()` validates and canonicalizes the path
3. `refresh_entries()` lists current directory level (non-recursive)
4. `start_scan()` launches background recursive scan
5. `preload_cache_index()` loads existing cache entries

**File Validation**
1. User selects file and presses Enter
2. `start_validation()` checks in-memory cache first (size + mtime match)
3. If cache miss or stale, spawns validation thread with progress channel
4. `compute_sha256_progress()` reads file in 64KB chunks, sending progress updates
5. Hash is compared against previous value (if exists in disk cache)
6. Result stored in `results` map and displayed in UI

**Background Scanning**
- `scan_dir_recursive()` walks entire tree under `work_root`
- Computes SHA256 for every file using `compute_sha256_simple()`
- Sends `CachedOk` or `CachedErr` messages via channel
- Main thread drains messages in `drain_scan_messages()`
- Persists results to disk cache automatically

## Constants

- `BUFFER_SIZE: usize = 64 * 1024` (64KB for file reading)
- `CACHE_TTL_SECS: u64 = 7 * 24 * 60 * 60` (7 days)
- `CACHE_MAX_FILES: usize = 2000`

## Known Warnings

- `ValidationRecord` struct has unused fields (`hash`, `validated_at`) - these are stored but not currently used in summary output. This is benign dead code.

## Dependencies

- `ratatui` 0.26 - TUI rendering
- `crossterm` 0.27 - Terminal control
- `sha2` 0.10 - SHA256 hashing
- `hex` 0.4 - Hex encoding
- `serde` + `serde_json` - Cache serialization
- `clap` 4 - CLI argument parsing (imported but not currently used)

## Important Invariants

1. **In-memory cache (`app.cache`)** must stay synchronized with disk cache
2. **Only current directory level is displayed** in file browser, but scanning is recursive
3. **Progress bar only updates** during active file validation, not background scanning
4. **Cache entries are validated** by size AND modification time before reuse
5. **UI never blocks** - all file I/O happens in background threads
