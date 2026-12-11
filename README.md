# Vaaluate (PoE2 Price Check)

A fast, lightweight, native Linux price-checking tool for **Path of Exile 2**, built in Rust with `eframe`/`egui`. Copy an item in-game (`Ctrl+C`), and Vaaluate automatically parses its stats, builds customizable trade queries, fetches live listings from the official PoE2 trade API, and calculates normalized price estimates using `poe.ninja` exchange rates.

![Vaaluate Preview](assets/preview.png)

---

## ✨ Features

### 📋 Seamless Item Parsing & In-Game Tooltip Preview
* **Clipboard Integration:** Automatically detects and loads copied PoE2 items when the window gains focus (supports both X11 and Wayland via `arboard`), or paste manually with `Ctrl+V`.
* **Smart Stat Matching:** Normalizes rolled values, handles `(Local)` vs. global stat variants (for weapons and armour defenses), recognizes socketed runes, implicits, enchants, fractured/desecrated/crafted mods, fixed-number mod wording, and singular/plural differences.
* **Pseudo Totals:** Automatically sums related modifiers across the item—such as **Total Elemental Resistance** (counting *all Elemental Resistances* $3\times$), **Total maximum Life/Mana/Energy Shield**, and **Total Attributes**—so you can search on combined totals instead of rigid individual affixes.
* **Authentic Tooltip Preview:** Renders a rarity-colored in-game style item preview alongside your filters that dynamically scales to fit your window.

### 🔍 Flexible Trade Search & Filtering
* **Three Mod Matching Modes:**
  * **All checked mods:** Requires every selected mod/pseudo stat to be present.
  * **At least N mods:** Searches for items matching at least $N$ of your checked modifiers (`count` group).
  * **Weighted sum:** Assigns relative importance weights to each mod and searches for items reaching a target percentage of your item's own score (requires `POESESSID`).
* **Quick Roll Scaling:** A single **Min Roll / Min Score** slider ($50\%–100\%$) scales down all checked modifier minimums at once.
* **Item Property Filters:** Toggleable filters for **Base Type**, minimum **Item Level (`ilvl`)**, minimum **Quality**, and **Corrupted** status (`Any` / `Yes` / `No`).
* **Direct Trade Links:** Open the exact generated search directly in your browser or copy the trade URL to share.

### 💰 Live Pricing & Market Intelligence
* **poe.ninja Currency Conversion:** Fetches hourly exchange rates for your active league to convert mixed-currency listings (Divine, Exalted, Chaos, Regal, Mirror, etc.) into a single comparable unit.
* **Smart Price Summary:** Calculates the **25th percentile to Median** price range (plus cheapest, median, and highest prices) across up to 100 of the cheapest online listings.
* **Price-Fixer & Stale Listing Protection:**
  * Automatically flags and excludes suspiciously underpriced outliers (configurable threshold, default $<40\%$ of the median when $\ge 5$ listings exist) to filter out price fixers.
  * Optional **Age Filter** to ignore stale listings older than a set number of days ($1–90$ days) from price calculations.
* **One-Click Whispers:** View seller names, item levels, color-coded listing ages, and copy direct trade whispers straight to your clipboard.

### ⚙️ Quality of Life, Caching & Safety
* **Automatic Rate Limiting:** Parses official PoE trade API rate-limit headers (`x-rate-limit-ip`, `x-rate-limit-account`, and `Retry-After`) across endpoints (`search`, `fetch`, `data`, `ninja`), automatically pacing requests and retrying on HTTP 429 so you never get timed out.
* **Price Check History:** Saves recent price checks locally so you can reload or re-check past items with one click.
* **Disk Caching & Persistence:** Caches the PoE2 trade stat database locally for 7 days (with a one-click refresh button for new game patches) and saves user preferences in standard XDG directories.
* **Optional Account Login (`POESESSID`):** Supports optional session cookie storage (saved with `0600` user-only permissions on Unix) to unlock higher filter complexity limits and weighted-sum queries.
* **Performance Diagnostics:** Non-blocking background worker threads keep the UI responsive, backed by optional Vsync toggles and terminal stall-watchdog logging.

---

## 🚀 Building & Running

### Prerequisites
* **Rust toolchain** (Edition 2024 / `rustc` 1.85+)
* **Linux display dependencies:** OpenGL (`glow`), X11, and/or Wayland development libraries (plus `xdg-open` for opening trade links in your browser).

### Build & Run
```bash
# Run in development mode (dependencies are pre-optimized in Cargo.toml for smooth UI performance)
cargo run

# Build an optimized release binary
cargo build --release
./target/release/Vaaluate
```

### Run Unit Tests
The test suite covers item parsing, local/global stat resolution, pseudo-stat aggregation, query generation, outlier/stale price summarization, and rate-limiting logic offline:
```bash
cargo test
```

---

## 📖 Usage

1. **Select your League** at the top of the window (loaded automatically from the PoE2 API).
2. **Copy an item in Path of Exile 2:** Hover over any item in-game and press `Ctrl+C`.
3. **Switch to Vaaluate:** Click the window (it will automatically read your clipboard) or press `Ctrl+V` anywhere inside the app.
4. **Adjust Filters:** Check/uncheck individual mods or pseudo totals, adjust the **Min Roll %** slider, or switch between **All**, **At least N**, and **Weighted sum** matching.
5. **Click "Price check"** (or enable *Search automatically on paste* in **Settings**) to view the price estimate and live listings.

---

## 📁 Data & Configuration Locations

Vaaluate follows standard XDG base directory conventions:

| Data | Default Path | Description |
| :--- | :--- | :--- |
| **Settings** | `~/.config/poe2-pricecheck/settings.json` | League, match mode, thresholds, UI & diagnostic preferences. |
| **Session Cookie** | `~/.config/poe2-pricecheck/poesessid` | Optional `POESESSID` stored separately with `600` file permissions. |
| **History** | `~/.local/share/poe2-pricecheck/history.json` | Saved recent item texts and price check results. |
| **Stat Cache** | `~/.cache/poe2-pricecheck/stats.json` | Cached PoE2 trade stat definitions (refreshed every 7 days). |

> **Tip:** Set the environment variable `POE2_DEBUG=1` when launching from a terminal to print detailed stat-database matching diagnostics.