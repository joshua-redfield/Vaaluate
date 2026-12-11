use eframe::egui;
use egui::{Color32, RichText};
use regex::Regex;
use reqwest::blocking::{Client, RequestBuilder};
use reqwest::header::HeaderMap;
use reqwest::StatusCode;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{fs, thread};

/// Pull application name from Cargo.toml
const APP_NAME: &str = env!("CARGO_PKG_NAME");
/// Pull application version from Cargo.toml
const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Display name
const DISPLAY_NAME: &str = "Vaaluate";

/// Root address of the official trade website and its API.
const BASE: &str = "https://www.pathofexile.com";
/// Maximum height (in points) of the listings table. If there are more rows than fit,
/// the table scrolls instead of pushing the rest of the page down.
const RESULTS_MAX_HEIGHT: f32 = 260.0;
/// Maximum height of the paste box. Long pasted text scrolls inside the box so the
/// filters and results below it stay visible.
const INPUT_MAX_HEIGHT: f32 = 140.0;
/// How small the item preview's text may be shrunk (as a fraction of normal size) to fit
/// beside the filter list.
const TOOLTIP_MIN_SCALE: f32 = 0.65;

// ───────────────────────── Text-cleanup helpers ─────────────────────────
// The game and the trade site write the same mod differently (specific numbers vs `#`,
// extra tags, markup). The regexes below (compiled once, on first use) and `canon`
// reduce both to a common form so they can be compared.

/// Matches a rolled value followed by its possible range, such as `32(25-35)`.
/// Capture group 1 is the rolled value (32); the range is discarded.
fn re_range() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(\d+(?:\.\d+)?)\(\d+(?:\.\d+)?-\d+(?:\.\d+)?\)").unwrap())
}
/// Matches any number in the text, whole (`32`) or decimal (`1.5`).
fn re_num() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\d+(?:\.\d+)?").unwrap())
}
/// Matches the trade site's text markup, `[Display]` or `[Key|Display]`.
/// Capture group 1 is the part that is meant to be shown to the reader.
fn re_markup() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"\[(?:[^\]|]*\|)?([^\]]*)\]").unwrap())
}

/// Reduces text to a canonical form so item lines and trade-site stat text can be compared.
/// It strips `[A|B]` markup, `+` signs and any "(Local)" label, collapses repeated
/// spaces, and lowercases. Both sides go through this function, so small wording or
/// formatting differences don't stop a stat from matching.
fn canon(text: &str) -> String {
    let t = re_markup().replace_all(text, "$1");
    let t = t.replace('+', "").to_lowercase().replace("(local)", "");
    t.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Matches the tag the game adds to the end of some mod lines, such as `(implicit)`,
/// `(rune)`, `(enchant)` or `(augmented)`. Capture group 1 is the tag name.
/// A looser form of a canonical stat text, used when the exact lookup finds nothing: "(s)" is
/// removed and a plural "s" at the end of a word is dropped. The game prints the plural when
/// the number calls for it ("Has 2 Charm Slots") but the trade site lists one text for every
/// number ("Has # Charm Slot"), so the two only meet once plurals are ignored. It is applied to
/// both sides, so a stat that differs only in plurals can't be missed.
fn loose(key: &str) -> String {
    key.replace("(s)", "")
        .split_whitespace()
        .map(|w| if w.len() > 3 && w.ends_with('s') && !w.ends_with("ss") { &w[..w.len() - 1] } else { w })
        .collect::<Vec<_>>()
        .join(" ")
}

fn re_suffix() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        Regex::new(r"(?i)\s*\((implicit|rune|enchant|augmented|crafted|fractured|desecrated)\)\s*$").unwrap()
    })
}

// ───────────────────────── Rate limiting ─────────────────────────
// The trade API limits how often requests may be made and reports its limits in response
// headers. The `Limiter` remembers our recent requests for each endpoint ("search",
// "fetch", ...), waits when another request would exceed a limit, and honours any
// restriction the server reports, including the delay in an HTTP 429 response.

/// The limits and request history for one endpoint.
#[derive(Default)]
struct Policy {
    /// Limits reported by the server, as (maximum requests, window length in seconds).
    rules: Vec<(u32, u64)>,
    /// When our own recent requests to this endpoint were made.
    hits: VecDeque<Instant>,
    /// Set when the server has told us to stop for a while; no requests before this time.
    blocked_until: Option<Instant>,
}

#[derive(Default)]
/// Rate-limit bookkeeping for every endpoint we call, keyed by a short endpoint name.
struct Limiter {
    inner: Mutex<HashMap<&'static str, Policy>>,
}

/// Parses a rate-limit header such as `8:10:60,15:60:120` into (a, b, c) triples.
/// For the limit headers these are (maximum requests, window seconds, penalty seconds);
/// for the matching "state" headers they are (current requests, window seconds, seconds
/// still restricted).
fn parse_triplets(h: &HeaderMap, name: &str) -> Vec<(u32, u64, u64)> {
    h.get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| {
            s.split(',')
                .filter_map(|part| {
                    let mut it = part.trim().split(':');
                    Some((
                        it.next()?.parse().ok()?,
                        it.next()?.parse().ok()?,
                        it.next()?.parse().ok()?,
                    ))
                })
                .collect()
        })
        .unwrap_or_default()
}

impl Limiter {
    /// How long to wait before the next request to `key` is allowed (zero if it can go now):
    /// the longest of any server-imposed block and, for each limit, the time until enough
    /// older requests have left the window.
    fn wait_time(&self, key: &'static str) -> Duration {
        let mut g = self.inner.lock().unwrap();
        let p = g.entry(key).or_default();
        let now = Instant::now();
        let mut wait = Duration::ZERO;
        if let Some(b) = p.blocked_until {
            if b > now {
                wait = b - now;
            } else {
                p.blocked_until = None;
            }
        }
        let longest = p.rules.iter().map(|r| r.1).max().unwrap_or(0);
        while let Some(&f) = p.hits.front() {
            if now.duration_since(f).as_secs() > longest + 1 {
                p.hits.pop_front();
            } else {
                break;
            }
        }
        for &(max, period) in &p.rules {
            let window = Duration::from_secs(period);
            let recent: Vec<Instant> = p
                .hits
                .iter()
                .copied()
                .filter(|h| now.duration_since(*h) < window)
                .collect();
            if max > 0 && recent.len() as u32 >= max {
                let idx = recent.len() - max as usize;
                let t = (recent[idx] + window).saturating_duration_since(now) + Duration::from_millis(100);
                wait = wait.max(t);
            }
        }
        wait
    }

    /// Waits until a request to `key` is allowed, then records it. `notify` receives a
    /// status message while waiting so the UI can show why nothing is happening.
    fn acquire(&self, key: &'static str, notify: &dyn Fn(String)) {
        loop {
            let w = self.wait_time(key);
            if w.is_zero() {
                break;
            }
            notify(format!("Rate limit: waiting {}s…", w.as_secs_f32().ceil() as u64));
            thread::sleep(w.min(Duration::from_secs(1)));
        }
        self.inner.lock().unwrap().entry(key).or_default().hits.push_back(Instant::now());
    }

    /// Updates the limits for `key` from a response's headers, and applies any restriction
    /// or `Retry-After` delay the server reports.
    fn record(&self, key: &'static str, h: &HeaderMap, status: StatusCode) {
        let mut g = self.inner.lock().unwrap();
        let p = g.entry(key).or_default();
        let now = Instant::now();

        let mut rules = Vec::new();
        for name in ["x-rate-limit-ip", "x-rate-limit-account"] {
            for (max, period, _) in parse_triplets(h, name) {
                rules.push((max, period));
            }
        }
        if !rules.is_empty() {
            p.rules = rules;
        }

        for name in ["x-rate-limit-ip-state", "x-rate-limit-account-state"] {
            for (cur, period, restricted) in parse_triplets(h, name) {
                if restricted > 0 {
                    p.blocked_until = Some(now + Duration::from_secs(restricted));
                } else if let Some(&(max, _)) = p.rules.iter().find(|r| r.1 == period) {
                    if cur >= max {
                        p.blocked_until = Some(now + Duration::from_secs(period.min(60)));
                    }
                }
            }
        }

        if status.as_u16() == 429 {
            let secs = h
                .get("retry-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.trim().parse::<u64>().ok())
                .unwrap_or(10);
            p.blocked_until = Some(now + Duration::from_secs(secs));
        }
    }
}

// ───────────────────────── Background work ─────────────────────────
// Network calls run on worker threads so the window never freezes. A worker sends `Msg`
// values back over a channel, and the UI thread applies them in `App::logic`.

/// The trade site's searchable stats, indexed by canonical text (see `canon`). One text maps to
/// every stat that uses it, as (group, id, is_local), because the same wording can exist
/// in several groups (explicit, implicit, rune, ...) or as separate local and global stats.
type StatsDb = HashMap<String, Vec<(String, String, bool)>>;

/// One row of the results table: a single item listed for sale.
struct Listing {
    amount: f64,
    currency: String,
    /// The price in one common unit, so listings in different currencies can be compared:
    /// the exchange rates' primary currency when rates are available, otherwise the
    /// cheapest listing's own currency. `None` if this price can't be converted.
    value: Option<f64>,
    /// True for listings priced suspiciously far below the rest (likely price fixers).
    outlier: bool,
    price: String,
    seller: String,
    ilvl: String,
    /// When the listing was posted, for display ("2026-11-26 05:26").
    listed: String,
    /// When the listing was posted, as seconds since the Unix epoch (`None` if unreadable).
    listed_at: Option<u64>,
    /// True if the listing is older than the user's age limit and is left out of the summary.
    stale: bool,
    whisper: Option<String>,
}

/// Price statistics over the loaded listings, all in the same unit (see `Listing::value`).
struct Summary {
    /// Currency the figures are quoted in when no exchange rates are available.
    base: String,
    n: usize,
    min: f64,
    p25: f64,
    median: f64,
    max: f64,
    dropped: usize,
    /// How many listings were left out because they were older than the age limit.
    stale_dropped: usize,
    /// True when every priced listing was older than the limit, so all were counted anyway.
    all_stale: bool,
    /// The age limit in days that was applied (0 if none).
    max_age_days: u64,
    unconverted: Vec<(String, usize)>,
}

/// Everything needed to display one completed price check.
struct Results {
    title: String,
    total: u64,
    url: String,
    listings: Vec<Listing>,
    summary: Option<Summary>,
    rates: Option<Arc<Rates>>,
}

/// Messages that worker threads send to the UI thread.
enum Msg {
    Status(String),
    Stats(Result<StatsDb, String>),
    Leagues(Result<Vec<String>, String>),
    Results(Result<Results, String>),
    Rates(String, Result<Rates, String>),
    /// The clipboard's text (read on a worker thread) and whether to use it even if unchanged.
    Clipboard(String, bool),
}

#[derive(Clone)]
/// What a worker thread uses to report back: sends a message and wakes the UI so it redraws.
struct Worker {
    tx: Sender<Msg>,
    ctx: egui::Context,
}
impl Worker {
    fn send(&self, m: Msg) {
        let _ = self.tx.send(m);
        self.ctx.request_repaint();
    }
    fn status(&self, s: String) {
        self.send(Msg::Status(s));
    }
}

/// Rate-limited request with one automatic retry on HTTP 429.
/// Sends one request through the rate limiter and returns the parsed JSON body. A 429
/// ("too many requests") response is retried once, after the limiter has recorded the
/// delay the server asked for.
fn api(
    lim: &Limiter,
    w: &Worker,
    key: &'static str,
    make: impl Fn() -> RequestBuilder,
) -> Result<Value, String> {
    for attempt in 0..2 {
        lim.acquire(key, &|s| w.status(s));
        let resp = make().send().map_err(|e| e.to_string())?;
        let status = resp.status();
        lim.record(key, resp.headers(), status);
        let body = resp.text().map_err(|e| e.to_string())?;
        if status.as_u16() == 429 && attempt == 0 {
            continue;
        }
        if !status.is_success() {
            return Err(format!("HTTP {status}: {body}"));
        }
        return serde_json::from_str(&body).map_err(|e| format!("Bad JSON: {e}"));
    }
    Err("Rate limited".into())
}

// ───────────────────────── League list ─────────────────────────

/// Fetches the leagues available in Path of Exile 2, for the league dropdown.
fn load_leagues(client: &Client, lim: &Limiter, w: &Worker) -> Result<Vec<String>, String> {
    w.status("Loading leagues…".into());
    let url = format!("{BASE}/api/trade2/data/leagues");
    let v = api(lim, w, "data", || client.get(&url))?;
    let ids: Vec<String> = v["result"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|e| e["realm"].as_str().map_or(true, |r| r.is_empty() || r == "poe2"))
        .filter_map(|e| e["id"].as_str().map(String::from))
        .collect();
    if ids.is_empty() {
        Err("No leagues returned".into())
    } else {
        Ok(ids)
    }
}

// ───────────────────────── Trade stat list ─────────────────────────
// The list of every searchable mod and its ID is large and rarely changes, so it is
// downloaded once and cached on disk for a week.

/// Where the stat list is cached: `$XDG_CACHE_HOME` or `~/.cache`, in a
/// `vaaluate` folder.
fn cache_path() -> Option<PathBuf> {
    app_dir("XDG_CACHE_HOME", &[".cache"]).map(|d| d.join("stats.json"))
}

/// This app's folder inside a standard per-user location: the folder named by the environment
/// variable `xdg_var` if it is set, otherwise `home_sub` inside the home folder. For example
/// `app_dir("XDG_CONFIG_HOME", &[".config"])` gives `~/.config/vaaluate`.
fn app_dir(xdg_var: &str, home_sub: &[&str]) -> Option<PathBuf> {
    let base = std::env::var_os(xdg_var).map(PathBuf::from).or_else(|| {
        let mut p = PathBuf::from(std::env::var_os("HOME")?);
        p.extend(home_sub);
        Some(p)
    })?;
    Some(base.join(APP_NAME.to_lowercase()))
}

/// Indexes the trade site's stat list by canonical text (see `canon`), recording each
/// stat's group, ID, and whether its text is marked "(Local)".
fn parse_stats(v: &Value) -> StatsDb {
    let mut db: StatsDb = HashMap::new();
    for g in v["result"].as_array().into_iter().flatten() {
        let kind = g["id"].as_str().unwrap_or("").to_string();
        for e in g["entries"].as_array().into_iter().flatten() {
            if let (Some(id), Some(text)) = (e["id"].as_str(), e["text"].as_str()) {
                let local = text.to_lowercase().contains("(local)");
                db.entry(canon(text)).or_default().push((kind.clone(), id.to_string(), local));
            }
        }
    }
    db
}

/// Loads the stat list from the disk cache, if it exists and is under 7 days old.
fn read_cache() -> Option<StatsDb> {
    let p = cache_path()?;
    let age = fs::metadata(&p).ok()?.modified().ok()?.elapsed().ok()?;
    if age > Duration::from_secs(7 * 86400) {
        return None;
    }
    let v: Value = serde_json::from_str(&fs::read_to_string(&p).ok()?).ok()?;
    let db = parse_stats(&v);
    (!db.is_empty()).then_some(db)
}

/// Returns the stat list from the cache, or downloads it (and caches it) when the cache
/// is missing or too old.
fn load_stats(client: &Client, lim: &Limiter, w: &Worker) -> Result<StatsDb, String> {
    if let Some(db) = read_cache() {
        return Ok(db);
    }
    w.status("Downloading stat list…".into());
    let url = format!("{BASE}/api/trade2/data/stats");
    let v = api(lim, w, "data", || client.get(&url))?;
    if let Some(p) = cache_path() {
        if let Some(d) = p.parent() {
            let _ = fs::create_dir_all(d);
        }
        let _ = fs::write(&p, v.to_string());
    }
    let db = parse_stats(&v);
    if db.is_empty() {
        return Err("Stat list was empty".into());
    }
    Ok(db)
}

/// Downloads (or loads from the cache) the stat list on a worker thread; the result arrives as a
/// `Msg::Stats`.
fn spawn_stats_load(client: &Client, lim: &Arc<Limiter>, worker: &Worker) {
    let (c, l, w) = (client.clone(), lim.clone(), worker.clone());
    thread::spawn(move || {
        let r = load_stats(&c, &l, &w);
        w.send(Msg::Stats(r));
    });
}

// ───────────────────────── Item parsing ─────────────────────────
// Turns the text copied from the game into an `Item`: its name, base type, properties,
// and each mod line matched (where possible) to a trade-site stat.

#[derive(Clone)]
/// One mod line from the pasted item, plus the search settings for it.
struct ModLine {
    /// The line as displayed: tag and roll range removed, e.g. "+32 to maximum Life".
    shown: String,
    /// The mod's category from its tag: "explicit" (no tag), "implicit", "rune", ...
    kind: String,
    /// The trade-site stat ID, or `None` when no stat in the trade list matches this line.
    id: Option<String>,
    /// True if the matched stat is the item-local variant, which changes the item's own base
    /// values (e.g. its armour) rather than the character's totals.
    local: bool,
    /// Canonical lookup text (see `canon`); shown on hover for unmatched lines to help
    /// work out why nothing matched.
    key: String,
    /// Whether this mod is included in the search.
    enabled: bool,
    /// Minimum value required in the search (0 = no minimum).
    min: f64,
    /// Average of the line's numbers; the basis for the default minimum.
    avg: f64,
    /// How much this mod counts in a weighted-sum search (1.0 = normal importance).
    weight: f64,
}

#[derive(Clone)]
/// A pseudo stat: a total combined from several mods (e.g. all resistances) that the trade
/// site can search on as one value.
struct PseudoLine {
    /// Name shown in the UI, e.g. "Total Elemental Resistance".
    label: String,
    /// The trade site's ID for this pseudo stat.
    id: String,
    /// The item's own total for this stat, summed across all its mods.
    total: f64,
    /// Whether this total is required by the search.
    enabled: bool,
    /// Minimum total required (0 = no minimum).
    min: f64,
    /// How much this total counts in a weighted-sum search (1.0 = normal importance).
    weight: f64,
}

#[derive(Clone)]
/// A parsed item, ready to be shown and searched.
struct Item {
    rarity: String,
    class: String,
    name: Option<String>,
    base: String,
    ilvl: Option<u32>,
    quality: Option<u32>,
    corrupted: bool,
    mods: Vec<ModLine>,
    pseudos: Vec<PseudoLine>,
    /// The pasted text split into its `--------` separated sections, kept so the preview card
    /// can redraw the item.
    sections: Vec<Vec<String>>,
}

/// Maps the item class shown in the game (such as "Body Armours") to the trade site's
/// category ID, so an item can be searched by type without matching its exact base.
/// Returns `None` for classes not listed. These IDs were written from memory of the trade
/// site, so if a search fails with HTTP 400, compare them with what the site itself sends.
fn category_for(class: &str) -> Option<&'static str> {
    Some(match class {
        "Rings" => "accessory.ring",
        "Amulets" => "accessory.amulet",
        "Belts" => "accessory.belt",
        "Helmets" => "armour.helmet",
        "Body Armours" => "armour.chest",
        "Gloves" => "armour.gloves",
        "Boots" => "armour.boots",
        "Shields" => "armour.shield",
        "Foci" => "armour.focus",
        "Quivers" => "armour.quiver",
        "Bows" => "weapon.bow",
        "Crossbows" => "weapon.crossbow",
        "Wands" => "weapon.wand",
        "Sceptres" => "weapon.sceptre",
        "Staves" => "weapon.staff",
        "Quarterstaves" => "weapon.warstaff",
        "Spears" => "weapon.spear",
        "Talismans" => "weapon.talisman",
        "Bucklers" => "armour.buckler",
        "Flails" => "weapon.flail",
        "One Hand Maces" => "weapon.onemace",
        "Two Hand Maces" => "weapon.twomace",
        _ => return None,
    })
}

/// The pieces of one cleaned-up mod line (see `normalize`).
struct LineParts {
    /// The mod's category from its tag ("explicit" when there is none).
    kind: String,
    /// The line with every number replaced by `#`, as the trade site writes its stats.
    lookup: String,
    /// The cleaned-up line for display, without the tag or roll range.
    shown: String,
    /// The numbers in the line, in order.
    values: Vec<f64>,
    /// True if the line carried an `(augmented)` tag (a boosted property value).
    augmented: bool,
}

/// Splits one mod line from the pasted item into the pieces the rest of the app needs.
///
/// Returns a `LineParts`:
/// - `kind`: the mod's category, taken from a trailing tag such as `(implicit)` or `(rune)`.
///   It is "explicit" when there is no tag, or only `(augmented)`, which marks a boosted
///   property rather than a category of mod.
/// - `lookup_text`: the line with every number replaced by `#`, the form the trade site uses
///   in its stat list (e.g. `+# to maximum Life`).
/// - `shown_text`: the cleaned-up line for display, without the tag or roll range.
/// - `values`: the numbers in the line, in order. A mod with several numbers
///   (e.g. "Adds 5 to 10 Fire Damage") gives several values.
/// - `augmented`: true if the line carried an `(augmented)` tag, which marks a boosted property
///   value rather than a category of mod.
///
/// The same steps apply to every mod line whatever its tag. For example,
/// `+32(25-35) to maximum Life (rune)` gives
/// kind "rune", lookup "+# to maximum Life", shown "+32 to maximum Life" and values [32.0].
fn normalize(line: &str) -> LineParts {
    let mut s = line.trim().to_string();
    let mut kind = "explicit".to_string();
    let mut augmented = false;
    // 1. Remove a trailing tag such as "(rune)" and remember it as the mod's kind.
    if let Some(k) = re_suffix().captures(&s).map(|c| c[1].to_lowercase()) {
        s = re_suffix().replace(&s, "").to_string();
        if k == "augmented" {
            augmented = true;
        } else {
            kind = k;
        }
    }
    // 2. Collapse "32(25-35)" to "32". This must happen before reading numbers, or the range
    //    limits (25 and 35) would be counted as values.
    let s = re_range().replace_all(&s, "$1").to_string();
    // 3. Read the rolled numbers.
    let values: Vec<f64> = re_num().find_iter(&s).filter_map(|m| m.as_str().parse().ok()).collect();
    // 4. Replace each number with `#`, the form used by the trade site's stat list.
    let lookup = re_num().replace_all(&s, "#").to_string();
    LineParts { kind, lookup, shown: s, values, augmented }
}

/// Chooses one stat from the candidates in a group, preferring the local or the global
/// variant as requested, but accepting the other if that is all there is.
fn pick_stat<'a>(
    c: &'a [(String, String, bool)],
    group: &str,
    prefer_local: bool,
) -> Option<&'a (String, String, bool)> {
    let in_group: Vec<&(String, String, bool)> = c.iter().filter(|e| e.0.as_str() == group).collect();
    in_group
        .iter()
        .find(|e| e.2 == prefer_local)
        .copied()
        .or_else(|| in_group.first().copied())
}

/// Looks up the trade-stat ID for a mod line, given its canonical key (see `canon`; the
/// caller computes it once because it is also needed elsewhere). `prefer_local` selects the
/// item-local variant (used for weapons, and for defence mods on armour). It tries the line's
/// own group first, then "explicit", then any non-pseudo group. Returns the ID and whether it
/// is a local stat. If no stat has exactly this text, a stat that differs only in singular
/// versus plural wording counts as a match (see `loose`).
fn find_stat(db: &StatsDb, kind: &str, key: &str, prefer_local: bool) -> Option<(String, bool)> {
    if let Some(found) = find_stat_exact(db, kind, key, prefer_local) {
        return Some(found);
    }
    // Scan for a stat that matches ignoring plurals. This only runs for lines the exact lookup
    // missed, and the length check skips almost every stat without any work.
    let want = loose(key);
    let c = db
        .iter()
        .filter(|(k, _)| k.len().abs_diff(key.len()) <= 4 && loose(k) == want)
        .min_by(|a, b| a.0.cmp(b.0)) // several can collapse together; pick one steadily
        .map(|(_, c)| c)?;
    choose_stat(c, kind, prefer_local)
}

/// Like `find_stat` but only accepts a stat whose text is exactly `key`: a single hash lookup.
fn find_stat_exact(db: &StatsDb, kind: &str, key: &str, prefer_local: bool) -> Option<(String, bool)> {
    choose_stat(db.get(key)?, kind, prefer_local)
}

/// Picks one stat from those sharing a text: the line's own group first, then "explicit", then
/// any group except pseudo. Within a group the local or global variant is chosen as requested.
fn choose_stat(c: &[(String, String, bool)], kind: &str, prefer_local: bool) -> Option<(String, bool)> {
    pick_stat(c, kind, prefer_local)
        .or_else(|| pick_stat(c, "explicit", prefer_local))
        .or_else(|| c.iter().find(|e| e.0.as_str() != "pseudo"))
        .map(|e| (e.1.clone(), e.2))
}

/// The other ways a line's numbers could appear in the trade site's text for its stat.
///
/// Normally every number in a line is a value that varies from item to item, so it becomes `#`.
/// But some stats have fixed numbers in their wording: "Every 5 Rage also grants 5% of Damage
/// taken Recouped as Life" is listed as "Every 5 Rage also grants #% of ...", where only the
/// second number varies. This returns, for each way of keeping some of the numbers as they are,
/// the text to look up and the numbers that remain variable (those are what a minimum applies
/// to). Variants that keep the fewest numbers fixed come first. The all-`#` form is not included,
/// since the caller has already tried it; lines with no numbers, or more than four, get none.
fn number_variants(shown: &str) -> Vec<(String, Vec<f64>)> {
    let nums: Vec<regex::Match<'_>> = re_num().find_iter(shown).collect();
    let n = nums.len();
    if n == 0 || n > 4 {
        return Vec::new();
    }
    let mut out: Vec<(u32, String, Vec<f64>)> = Vec::new();
    // Bit i of `mask` set = the i-th number stays as written. Mask 0 (all `#`) is skipped.
    for mask in 1..(1u32 << n) {
        let mut text = String::new();
        let mut variable = Vec::new();
        let mut last = 0;
        for (i, m) in nums.iter().enumerate() {
            text.push_str(&shown[last..m.start()]);
            if mask & (1 << i) != 0 {
                text.push_str(m.as_str());
            } else {
                text.push('#');
                if let Ok(v) = m.as_str().parse::<f64>() {
                    variable.push(v);
                }
            }
            last = m.end();
        }
        text.push_str(&shown[last..]);
        out.push((mask.count_ones(), text, variable));
    }
    out.sort_by_key(|(fixed, _, _)| *fixed); // stable: ties stay in position order
    out.into_iter().map(|(_, text, variable)| (text, variable)).collect()
}

// ───────────────────────── Pseudo stats ─────────────────────────

/// Finds the trade-site ID of a pseudo stat (a total across all of an item's mods, such as
/// "total elemental resistance") by searching the "pseudo" group for text that contains
/// every word in `must` and none of `must_not`. IDs are found at run time rather than
/// hard-coded because the exact wording can change between game patches.
fn find_pseudo(db: &StatsDb, must: &[&str], must_not: &[&str]) -> Option<String> {
    // Several pseudo stats can match the keywords. Keep the one with the shortest text (the
    // most general); ties go to the alphabetically first so the choice is the same every run.
    let mut best: Option<(&String, &String)> = None; // (text, id)
    for (text, cands) in db {
        let Some((_, id, _)) = cands.iter().find(|e| e.0 == "pseudo") else { continue };
        // The keys of `db` are already canonical (lowercase), so they can be searched directly.
        if must.iter().all(|k| text.contains(k)) && !must_not.iter().any(|k| text.contains(k)) {
            let better = match best {
                None => true,
                Some((bt, _)) => (text.len(), text) < (bt.len(), bt),
            };
            if better {
                best = Some((text, id));
            }
        }
    }
    best.map(|(_, id)| id.clone())
}

/// Adds up related mods across the whole item to produce pseudo totals (for example all
/// fire, cold and lightning resistances; "all elemental resistances" counts three times,
/// once per element). A total is only offered if the trade site has a matching pseudo stat.
/// Searching on a total ("at least 80 total resistance") is usually better than requiring
/// specific individual mods.
fn build_pseudos(mods: &[ModLine], db: &StatsDb) -> Vec<PseudoLine> {
    let (mut ele, mut life, mut mana, mut es) = (0.0, 0.0, 0.0, 0.0);
    let (mut st, mut dx, mut iq) = (0.0, 0.0, 0.0);
    for m in mods {
        let parts = normalize(&m.shown);
        let v = parts.values.first().copied().unwrap_or(0.0);
        match parts.lookup.as_str() {
            "+# to maximum Life" => life += v,
            "+# to maximum Mana" => mana += v,
            "+# to maximum Energy Shield" => es += v,
            "+#% to Fire Resistance" | "+#% to Cold Resistance" | "+#% to Lightning Resistance" => ele += v,
            "+#% to all Elemental Resistances" => ele += 3.0 * v,
            "+# to Strength" => st += v,
            "+# to Dexterity" => dx += v,
            "+# to Intelligence" => iq += v,
            "+# to all Attributes" => {
                st += v;
                dx += v;
                iq += v;
            }
            _ => {}
        }
    }
    // One entry per pseudo stat: (label shown in the UI, the item's total, words the trade
    // stat's text must contain, words it must not). The exclusions stop, for example, the
    // general elemental total from matching the single-element ones.
    let rows: [(&str, f64, &[&str], &[&str]); 7] = [
        ("Total Elemental Resistance", ele, &["total", "elemental", "resistance"], &["fire", "cold", "lightning", "chaos"]),
        ("Total maximum Life", life, &["total", "maximum life"], &["%", "regen", "leech"]),
        ("Total maximum Mana", mana, &["total", "maximum mana"], &["%", "regen", "leech"]),
        ("Total maximum Energy Shield", es, &["total", "energy shield"], &["%", "recharge"]),
        ("Total to Strength", st, &["total", "strength"], &["%", "dexterity", "intelligence", "all attributes"]),
        ("Total to Dexterity", dx, &["total", "dexterity"], &["%", "strength", "intelligence", "all attributes"]),
        ("Total to Intelligence", iq, &["total", "intelligence"], &["%", "strength", "dexterity", "all attributes"]),
    ];
    rows.iter()
        .filter(|(_, total, _, _)| *total > 0.0)
        .filter_map(|(label, total, must, must_not)| {
            let id = find_pseudo(db, must, must_not)?;
            Some(PseudoLine { label: label.to_string(), id, total: *total, enabled: false, min: 0.0, weight: 1.0 })
        })
        .collect()
}

/// Formats a number without a pointless decimal (`16` rather than `16.0`).
fn fmt_num(a: f64) -> String {
    if (a - a.round()).abs() < 0.05 {
        format!("{}", a.round() as i64)
    } else {
        format!("{a:.1}")
    }
}

// ───────────────────────── Price summary ─────────────────────────
// Listings are priced in many currencies. Exchange rates from poe.ninja convert them to
// one unit so they can be compared, and the summary describes the typical price.

/// The value at fraction `p` (0.0 to 1.0) of an ascending-sorted, non-empty slice,
/// interpolating between neighbours. `p = 0.5` is the median.
fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.len() == 1 {
        return sorted[0];
    }
    let pos = p * (sorted.len() - 1) as f64;
    let (lo, hi) = (pos.floor() as usize, pos.ceil() as usize);
    sorted[lo] + (sorted[hi] - sorted[lo]) * (pos - lo as f64)
}

#[derive(Clone)]
/// Currency exchange rates from poe.ninja for one league.
struct Rates {
    /// The currency every value below is expressed in (poe.ninja's reference currency).
    primary: String,
    /// The value of one unit of each currency, in the primary currency, indexed by
    /// lowercase currency ID.
    values: HashMap<String, f64>,
}

/// Reads poe.ninja's currency overview. Each currency's `primaryValue` is the price of one
/// unit in the overview's primary currency; the primary currency itself is added with a value of 1.
fn parse_rates(v: &Value) -> Result<Rates, String> {
    let primary = match &v["core"]["primary"] {
        Value::String(s) => s.clone(),
        o => o["id"].as_str().unwrap_or("").to_string(),
    }
    .to_lowercase();
    let mut values = HashMap::new();
    for l in v["lines"].as_array().into_iter().flatten() {
        if let (Some(id), Some(pv)) = (l["id"].as_str(), l["primaryValue"].as_f64()) {
            if pv > 0.0 {
                values.insert(id.to_lowercase(), pv);
            }
        }
    }
    if !primary.is_empty() {
        values.entry(primary.clone()).or_insert(1.0);
    }
    if values.len() < 2 {
        return Err("poe.ninja returned no usable rates".into());
    }
    Ok(Rates { primary, values })
}

/// Downloads exchange rates for a league: finds the poe.ninja league whose name or ID matches
/// the trade league, then fetches that league's currency overview.
fn load_rates(client: &Client, lim: &Limiter, w: &Worker, league: &str) -> Result<Rates, String> {
    let leagues = api(lim, w, "ninja", || client.get("https://poe.ninja/poe2/api/economy/leagues"))?;
    let want = league.to_lowercase();
    let id = leagues
        .as_array()
        .into_iter()
        .flatten()
        .find(|e| {
            e["name"].as_str().map_or(false, |n| n.to_lowercase() == want)
                || e["id"].as_str().map_or(false, |n| n.to_lowercase() == want)
        })
        .and_then(|e| e["id"].as_str().map(String::from))
        .ok_or_else(|| format!("{league} isn't listed on poe.ninja"))?;
    let url = format!(
        "https://poe.ninja/poe2/api/economy/exchange/current/overview?league={}&type=Currency",
        id.replace(' ', "%20")
    );
    let v = api(lim, w, "ninja", || client.get(&url))?;
    parse_rates(&v)
}

/// Chooses the currency to display prices in: the most valuable of the common currencies
/// (mirror, divine, exalted, chaos, regal) that is still worth no more than the median
/// price, so quoted numbers are around 1 or higher instead of tiny fractions. If even the
/// cheapest of them is worth more than the median, that cheapest one is used.
fn auto_unit(r: &Rates, median: f64) -> (String, f64) {
    let cands = ["mirror", "divine", "exalted", "chaos", "regal"];
    let mut best: Option<(String, f64)> = None;
    for c in cands {
        if let Some(&v) = r.values.get(c) {
            if v <= median && best.as_ref().map_or(true, |b| v > b.1) {
                best = Some((c.to_string(), v));
            }
        }
    }
    best.or_else(|| {
        cands
            .iter()
            .filter_map(|c| r.values.get(*c).map(|v| (c.to_string(), *v)))
            .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
    })
    .unwrap_or((r.primary.clone(), 1.0))
}

/// The currency to display prices in, and that currency's value: the user's choice if it
/// has a rate, otherwise the automatic choice from `auto_unit`.
fn unit_for(r: &Rates, choice: &str, median: f64) -> (String, f64) {
    if choice != "auto" {
        if let Some(&v) = r.values.get(choice) {
            return (choice.to_string(), v);
        }
    }
    auto_unit(r, median)
}

/// Formats a price with fewer decimals the larger it is: whole numbers from 10 up, one
/// decimal from 1 up, two decimals below 1.
fn fmt_val(a: f64) -> String {
    if a >= 10.0 {
        format!("{}", a.round() as i64)
    } else if a >= 1.0 {
        format!("{a:.1}")
    } else {
        format!("{a:.2}")
    }
}

/// The currency prices are shown in for these results, and that currency's value (divide a
/// stored amount by it to convert). With exchange rates this is the user's choice or the
/// automatic one; without them it is the currency the summary was computed in.
fn display_unit(res: &Results, choice: &str) -> (String, f64) {
    match (&res.rates, &res.summary) {
        (Some(r), Some(sm)) => unit_for(r, choice, sm.median),
        (None, Some(sm)) => (sm.base.clone(), 1.0),
        _ => (String::new(), 1.0),
    }
}

/// The one-line price estimate for a set of results, such as "≈ 2–3 regal": from the lower
/// quartile to the median of the loaded listings, shown in the currency chosen by `choice`
/// ("auto" picks one). Returns `None` if there is no summary (for example, no listings).
fn summary_headline(res: &Results, choice: &str) -> Option<String> {
    let sm = res.summary.as_ref()?;
    let (cur, per) = display_unit(res, choice);
    let (lo, mid) = (sm.p25 / per, sm.median / per);
    Some(if (mid - lo).abs() < 0.05 * mid.max(0.01) {
        format!("≈ {} {}", fmt_val(mid), cur)
    } else {
        format!("≈ {}–{} {}", fmt_val(lo), fmt_val(mid), cur)
    })
}

/// Converts every listing to one common unit and computes price statistics. With exchange
/// rates, every currency is converted to the rates' primary currency; without them, only
/// listings in the cheapest listing's currency are counted. Once there are at least 5
/// listings, any priced under `outlier_frac` of the median is flagged as a likely price fixer and left
/// out of the statistics. Listings older than `max_age` seconds are left out too. Returns `None`
/// when no listing has a usable price.
fn summarize(
    listings: &mut [Listing],
    rates: Option<&Rates>,
    max_age: Option<u64>,
    outlier_frac: f64,
) -> Option<Summary> {
    let base = listings.iter().find(|l| l.amount > 0.0)?.currency.clone();
    let now = now_secs();
    for l in listings.iter_mut() {
        l.outlier = false;
        l.stale = match (max_age, l.listed_at) {
            (Some(limit), Some(t)) => now.saturating_sub(t) > limit,
            _ => false,
        };
        l.value = if l.amount <= 0.0 {
            None
        } else if let Some(r) = rates {
            r.values.get(&l.currency.to_lowercase()).map(|v| v * l.amount)
        } else if l.currency == base {
            Some(l.amount)
        } else {
            None
        };
    }
    // Listings older than the age limit are left out, unless that would leave nothing: then they
    // are all counted (and the summary says so) rather than reporting no price at all.
    let any_fresh = listings.iter().any(|l| l.value.is_some() && !l.stale);
    let all_stale = !any_fresh && listings.iter().any(|l| l.value.is_some() && l.stale);
    let counted = |l: &Listing| !l.stale || all_stale;
    let stale_dropped = if all_stale { 0 } else { listings.iter().filter(|l| l.stale && l.value.is_some()).count() };

    let mut all: Vec<f64> = listings.iter().filter(|l| counted(*l)).filter_map(|l| l.value).collect();
    if all.is_empty() {
        return None;
    }
    all.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let med = percentile(&all, 0.5);

    let mut dropped = 0;
    if all.len() >= 5 {
        for l in listings.iter_mut() {
            if !counted(&*l) {
                continue;
            }
            if let Some(v) = l.value {
                if v < med * outlier_frac {
                    l.outlier = true;
                    dropped += 1;
                }
            }
        }
    }
    let mut clean: Vec<f64> = listings.iter().filter(|l| counted(*l) && !l.outlier).filter_map(|l| l.value).collect();
    if clean.is_empty() {
        clean = all.clone();
    }
    clean.sort_by(|a, b| a.partial_cmp(b).unwrap());

    let mut unconverted: Vec<(String, usize)> = Vec::new();
    for l in listings.iter().filter(|l| l.value.is_none()) {
        match unconverted.iter_mut().find(|(c, _)| *c == l.currency) {
            Some((_, n)) => *n += 1,
            None => unconverted.push((l.currency.clone(), 1)),
        }
    }
    Some(Summary {
        base,
        n: clean.len(),
        min: clean[0],
        p25: percentile(&clean, 0.25),
        median: percentile(&clean, 0.5),
        max: *clean.last().unwrap(),
        dropped,
        stale_dropped,
        all_stale,
        max_age_days: max_age.map(|m| m / 86400).unwrap_or(0),
        unconverted,
    })
}

/// Parses text copied from the game (Ctrl+C over an item) into an `Item`. The text is split
/// into sections at the `--------` lines: the first holds the class, rarity, name and base
/// type, and the rest hold properties, requirements and mods. Returns `None` if the text
/// isn't recognisable as an item. `db` is the trade stat list, which is `None` while it is
/// still loading; no mods can be matched until it arrives.
fn parse_item(text: &str, db: Option<&StatsDb>) -> Option<Item> {
    let norm = text.replace('\r', "");
    let sections: Vec<Vec<&str>> = norm
        .split("--------")
        .map(|s| s.lines().map(str::trim).filter(|l| !l.is_empty()).collect())
        .collect();
    let head = sections.first()?;
    let rarity = head.iter().find_map(|l| l.strip_prefix("Rarity:"))?.trim().to_string();
    let class = head
        .iter()
        .find_map(|l| l.strip_prefix("Item Class:"))
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let rest: Vec<&str> = head
        .iter()
        .filter(|l| !l.starts_with("Item Class:") && !l.starts_with("Rarity:"))
        .copied()
        .collect();
    let (name, base) = match (rarity.as_str(), rest.as_slice()) {
        ("Unique" | "Rare", [n, b, ..]) => (Some(n.to_string()), b.to_string()),
        (_, [b, ..]) => (None, b.to_string()),
        _ => return None,
    };

    let mut ilvl = None;
    let mut quality = None;
    let mut corrupted = false;
    // Mods on weapons, and defence mods (armour, evasion, energy shield) on armour pieces, are
    // usually "local": they change the item's own base values rather than the character's
    // totals. The trade site has separate local and global stats, so these item types prefer
    // the local one when it exists.
    let cat = category_for(&class);
    let is_weapon = cat.map_or(false, |c| c.starts_with("weapon."));
    let is_armour = cat.map_or(false, |c| c.starts_with("armour.") && c != "armour.quiver");
    let mut mods = Vec::new();
    for sec in sections.iter().skip(1) {
        for line in sec {
            if let Some(v) = line.strip_prefix("Item Level:") {
                ilvl = v.trim().parse().ok();
                continue;
            }
            if let Some(v) = line.strip_prefix("Quality:") {
                quality = re_num().find(v).and_then(|m| m.as_str().parse().ok());
                continue;
            }
            if *line == "Corrupted" {
                corrupted = true;
                continue;
            }
            if line.starts_with('{') || line.starts_with('}') {
                continue; // description lines from the "advanced" copy format, not mods
            }
            let Some(db) = db else { continue };
            let LineParts { kind, lookup: text, shown, values: vals, .. } = normalize(line);
            let key = canon(&text);
            let defence = key.contains("armour") || key.contains("evasion") || key.contains("energy shield");
            let prefer_local = is_weapon || (is_armour && defence);
            // Look the stat up three ways: the text with every number as `#`; with some numbers
            // kept as written (a stat can have fixed numbers in its wording); and ignoring plurals.
            let mut found = find_stat_exact(db, &kind, &key, prefer_local);
            let mut variable_vals = vals;
            if found.is_none() {
                for (lookup, variable) in number_variants(&shown) {
                    if let Some(f) = find_stat_exact(db, &kind, &canon(&lookup), prefer_local) {
                        found = Some(f);
                        variable_vals = variable; // a fixed number isn't something to put a minimum on
                        break;
                    }
                }
            }
            if found.is_none() {
                found = find_stat(db, &kind, &key, prefer_local);
            }
            let (id, local) = match found {
                Some((i, l)) => (Some(i), l),
                None => (None, false),
            };
            let tagged = kind != "explicit"; // a real tag such as (implicit) or (rune)
            let looks_like_mod = tagged || (shown.chars().any(|c| c.is_ascii_digit()) && !shown.contains(':'));
            if id.is_none() && !looks_like_mod {
                continue;
            }
            let avg = if variable_vals.is_empty() {
                0.0
            } else {
                variable_vals.iter().sum::<f64>() / variable_vals.len() as f64
            };
            let enabled = id.is_some()
                && rarity != "Unique"
                && matches!(kind.as_str(), "explicit" | "fractured" | "desecrated" | "crafted");
            mods.push(ModLine { shown, kind, id, local, key, enabled, min: 0.0, avg, weight: 1.0 });
        }
    }
    let sections: Vec<Vec<String>> = sections
        .iter()
        .map(|sec| sec.iter().map(|l| l.to_string()).collect())
        .collect();
    let pseudos = db.map(|d| build_pseudos(&mods, d)).unwrap_or_default();
    Some(Item { rarity, class, name, base, ilvl, quality, corrupted, mods, pseudos, sections })
}

// ───────────────────────── Searching ─────────────────────────
// Building the trade search from the item and the user's filter choices, then running it.

#[derive(Clone, Copy, PartialEq)]
/// A three-way filter choice: don't filter, require "yes", or require "no".
enum Tri {
    Any,
    Yes,
    No,
}
impl Tri {
    fn label(self) -> &'static str {
        match self {
            Tri::Any => "Any",
            Tri::Yes => "Yes",
            Tri::No => "No",
        }
    }
}

/// How the checked mods are combined in a search.
#[derive(Clone, Copy, PartialEq)]
enum MatchMode {
    /// Every checked mod must be present.
    All,
    /// At least N of the checked mods must be present.
    AtLeast,
    /// Each checked mod has a weight; the weighted total must reach a minimum score, so a
    /// strong roll on one mod can make up for a weaker one on another.
    Weighted,
}

impl MatchMode {
    fn label(self) -> &'static str {
        match self {
            MatchMode::All => "All checked mods",
            MatchMode::AtLeast => "At least N mods",
            MatchMode::Weighted => "Weighted sum",
        }
    }

    /// Short name used in the saved settings file.
    fn key(self) -> &'static str {
        match self {
            MatchMode::All => "all",
            MatchMode::AtLeast => "at_least",
            MatchMode::Weighted => "weighted",
        }
    }

    fn from_key(k: &str) -> MatchMode {
        match k {
            "at_least" => MatchMode::AtLeast,
            "weighted" => MatchMode::Weighted,
            _ => MatchMode::All,
        }
    }
}

/// The user's filter choices for one search, copied out of the UI so the search can run on a
/// worker thread.
#[derive(Clone)]
struct Opts {
    max_listings: usize,
    league: String,
    sess: String,
    match_base: bool,
    use_ilvl: bool,
    ilvl_min: u32,
    use_quality: bool,
    quality_min: u32,
    corrupted: Tri,
    /// How the checked mods are combined.
    mode: MatchMode,
    /// For `MatchMode::AtLeast`: how many of the checked mods must be present.
    count_min: u32,
    /// For `MatchMode::Weighted`: the minimum score, as a percentage of this item's own score.
    score_pct: f64,
    /// Listings older than this many seconds are left out of the price summary (`None` = keep all).
    max_age_secs: Option<u64>,
    /// Listings priced under this fraction of the median are treated as price fixers.
    outlier_frac: f64,
}

/// How many stat filters (checked mods plus checked pseudo totals) a search would send. The
/// trade API rejects searches with too many ("query is too complex"), and the limit is lower
/// when not logged in.
fn stat_filter_count(it: &Item) -> usize {
    checked_mod_count(it) + it.pseudos.iter().filter(|p| p.enabled).count()
}

/// How many of the item's mods are checked and can actually be searched (they matched a stat).
fn checked_mod_count(it: &Item) -> usize {
    it.mods.iter().filter(|m| m.enabled && m.id.is_some()).count()
}

/// The sum of the weights of everything checked, which is the score this item itself would get
/// in a weighted-sum search.
fn total_importance(it: &Item) -> f64 {
    // Starting from 0.0 matters: summing an empty list gives -0.0, which would print as "-0.0".
    0.0 + it.mods.iter().filter(|m| m.enabled && m.id.is_some()).map(|m| m.weight).sum::<f64>()
        + it.pseudos.iter().filter(|p| p.enabled).map(|p| p.weight).sum::<f64>()
}

/// One stat filter for a trade search: the stat's ID, with a minimum value if `min` is above 0.
fn stat_filter(id: &str, min: f64) -> Value {
    let mut f = json!({ "id": id, "disabled": false });
    if min > 0.0 {
        f["value"] = json!({ "min": min });
    }
    f
}

/// Builds the trade API's "weighted sum" stat group from the checked mods and pseudo totals.
///
/// Each stat's weight in the API multiplies the listing's value for that stat. To make the
/// weights mean "how much I care about this mod", each stat's per-unit weight is its
/// importance divided by this item's own value for it, so the item itself scores exactly the
/// sum of the importances. The required minimum is `score_pct` percent of that sum, which
/// lets a better roll on one mod make up for a slightly worse one on another.
/// Returns `None` when nothing is checked.
fn weighted_group(it: &Item, score_pct: f64) -> Option<Value> {
    let round6 = |x: f64| (x * 1e6).round() / 1e6;
    // A weighted filter: the importance spread over the item's own value for the stat.
    let weight_filter = |id: &str, weight: f64, own_value: f64| {
        let per_unit = if own_value > 0.0 { weight / own_value } else { weight };
        json!({ "id": id, "value": { "weight": round6(per_unit) } })
    };
    let mut filters: Vec<Value> = it
        .mods
        .iter()
        .filter(|m| m.enabled)
        .filter_map(|m| m.id.as_ref().map(|id| weight_filter(id, m.weight, m.avg)))
        .collect();
    filters.extend(it.pseudos.iter().filter(|p| p.enabled).map(|p| weight_filter(&p.id, p.weight, p.total)));
    let total = total_importance(it);
    if filters.is_empty() || total <= 0.0 {
        return None;
    }
    // A hair below the exact target so that rounding can't exclude an identical item.
    let min = (((total * score_pct / 100.0) - 0.005) * 100.0).floor() / 100.0;
    Some(json!({ "type": "weight", "value": { "min": min.max(0.01) }, "filters": filters }))
}

/// Builds the JSON body of a trade search: the item type (or exact name and base for uniques),
/// rarity, ilvl/quality/corruption filters, and the stat filters. Pseudo totals are always
/// required; individual mods are all required unless `count_min` asks for "at least N".
/// Results are sorted by price, cheapest first.
fn build_query(it: &Item, o: &Opts) -> Result<Value, String> {
    let cat = category_for(&it.class);
    let mut query = json!({ "status": { "option": "online" } });

    let magic = it.rarity == "Magic";
    if magic && cat.is_none() {
        return Err("Magic item with unknown category; can't price it".into());
    }
    let use_base = !magic && (o.match_base || cat.is_none());
    if use_base {
        query["type"] = json!(it.base);
    }
    if it.rarity == "Unique" {
        query["name"] = json!(it.name);
    }

    let mut type_filters = serde_json::Map::new();
    if !use_base {
        if let Some(c) = cat {
            type_filters.insert("category".into(), json!({ "option": c }));
        }
    }
    if it.rarity == "Rare" || magic {
        type_filters.insert("rarity".into(), json!({ "option": "nonunique" }));
    }

    let mut misc = serde_json::Map::new();
    if o.use_ilvl {
        misc.insert("ilvl".into(), json!({ "min": o.ilvl_min }));
    }
    if o.use_quality {
        misc.insert("quality".into(), json!({ "min": o.quality_min }));
    }
    match o.corrupted {
        Tri::Yes => {
            misc.insert("corrupted".into(), json!({ "option": "true" }));
        }
        Tri::No => {
            misc.insert("corrupted".into(), json!({ "option": "false" }));
        }
        Tri::Any => {}
    }

    let mut filters = serde_json::Map::new();
    if !type_filters.is_empty() {
        filters.insert("type_filters".into(), json!({ "filters": type_filters }));
    }
    if !misc.is_empty() {
        filters.insert("misc_filters".into(), json!({ "filters": misc }));
    }
    query["filters"] = Value::Object(filters);

    let mod_filters: Vec<Value> =
        it.mods.iter().filter(|m| m.enabled).filter_map(|m| m.id.as_ref().map(|id| stat_filter(id, m.min))).collect();
    let pseudo_filters: Vec<Value> = it.pseudos.iter().filter(|p| p.enabled).map(|p| stat_filter(&p.id, p.min)).collect();

    let mut stats: Vec<Value> = Vec::new();
    let mut weighted_used = false;
    let weighted = if o.mode == MatchMode::Weighted { weighted_group(it, o.score_pct) } else { None };
    if let Some(group) = weighted {
        // In weighted mode the checked mods and totals all go into the one weighted group.
        weighted_used = true;
        stats.push(json!({ "type": "and", "filters": [] }));
        stats.push(group);
    } else if o.mode == MatchMode::AtLeast && mod_filters.len() >= 2 {
        let n = o.count_min.clamp(1, mod_filters.len() as u32);
        stats.push(json!({ "type": "and", "filters": pseudo_filters }));
        stats.push(json!({ "type": "count", "filters": mod_filters, "value": { "min": n } }));
    } else {
        let mut all = pseudo_filters;
        all.extend(mod_filters);
        stats.push(json!({ "type": "and", "filters": all }));
    }
    query["stats"] = Value::Array(stats);

    let mut body = json!({ "query": query, "sort": { "price": "asc" } });
    if weighted_used {
        // The weighted-sum group needs the newer search engine (as Path of Building's PoE2
        // trade search also requests).
        body["engine"] = json!("new");
    }
    Ok(body)
}

/// Formats a listing's price amount, dropping the decimal point from whole numbers.
fn fmt_amount(a: f64) -> String {
    if a.fract() == 0.0 { format!("{}", a as i64) } else { format!("{a}") }
}

/// Runs one complete price check: searches, fetches details for the cheapest listings in
/// batches of 10 (the most the API returns per request), converts prices using the exchange
/// rates when available, and builds the summary.
fn run_search(
    client: &Client,
    lim: &Limiter,
    w: &Worker,
    it: &Item,
    o: &Opts,
    rates: Option<Arc<Rates>>,
) -> Result<Results, String> {
    let query = build_query(it, o)?;
    let league = o.league.trim().replace(' ', "%20");
    let sess = o.sess.trim().to_string();
    let with_cookie = |rb: RequestBuilder| {
        if sess.is_empty() { rb } else { rb.header("Cookie", format!("POESESSID={sess}")) }
    };

    w.status("Searching…".into());
    let url = format!("{BASE}/api/trade2/search/poe2/{league}");
    let resp = api(lim, w, "search", || with_cookie(client.post(&url).json(&query)))?;

    let id = resp["id"].as_str().ok_or_else(|| format!("Unexpected response: {resp}"))?.to_string();
    let total = resp["total"].as_u64().unwrap_or(0);
    let ids: Vec<String> = resp["result"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).take(o.max_listings.clamp(1, 100)).collect())
        .unwrap_or_default();
    let title = format!("{} {}", it.name.clone().unwrap_or_default(), it.base).trim().to_string();
    let link = format!("{BASE}/trade2/search/poe2/{league}/{id}");
    if ids.is_empty() {
        return Ok(Results { title, total, url: link, listings: vec![], summary: None, rates: None });
    }

    let mut listings = Vec::new();
    let batches = ids.len().div_ceil(10);
    for (i, chunk) in ids.chunks(10).enumerate() {
        w.status(format!("Fetching listings ({}/{})…", i + 1, batches));
        let furl = format!("{BASE}/api/trade2/fetch/{}?query={id}", chunk.join(","));
        let fetched = match api(lim, w, "fetch", || with_cookie(client.get(&furl))) {
            Ok(v) => v,
            Err(e) if listings.is_empty() => return Err(e),
            Err(_) => break, // a later batch failed: show the listings already fetched, not nothing
        };
        for r in fetched["result"].as_array().into_iter().flatten() {
            let l = &r["listing"];
            let amount = l["price"]["amount"].as_f64().unwrap_or(0.0);
            let currency = l["price"]["currency"].as_str().unwrap_or("?").to_string();
            let price = if amount > 0.0 { format!("{} {}", fmt_amount(amount), currency) } else { "?".into() };
            listings.push(Listing {
                amount,
                currency,
                value: None,
                outlier: false,
                stale: false,
                price,
                seller: l["account"]["name"].as_str().unwrap_or("?").to_string(),
                ilvl: r["item"]["ilvl"].as_u64().map(|n| n.to_string()).unwrap_or_default(),
                listed: l["indexed"]
                    .as_str()
                    .map(|s| s.replace('T', " ").chars().take(16).collect())
                    .unwrap_or_default(),
                listed_at: l["indexed"].as_str().and_then(parse_iso),
                whisper: l["whisper"].as_str().map(String::from),
            });
        }
    }
    let mut used_rates = rates.clone();
    let mut summary = summarize(&mut listings, rates.as_deref(), o.max_age_secs, o.outlier_frac);
    if summary.is_none() && rates.is_some() {
        used_rates = None; // none of the listed currencies had an exchange rate, so fall back to a single-currency summary
        summary = summarize(&mut listings, None, o.max_age_secs, o.outlier_frac);
    }
    Ok(Results { title, total, url: link, listings, summary, rates: used_rates })
}

// ───────────────────────── Saved settings ─────────────────────────
// A few preferences are remembered between runs, in `~/.config/vaaluate/settings.json`.
// The POESESSID cookie is saved too, but in a separate file (see `save_session`) so that
// `settings.json` can be shared, for example in a bug report, without leaking it.

/// The preferences that are saved. Compared against the saved copy each frame to detect
/// changes (hence `PartialEq`).
#[derive(Clone, PartialEq)]
struct Settings {
    /// The selected league.
    league: String,
    /// How many of the cheapest listings to load (10 to 100).
    max_listings: usize,
    /// Whether old listings are left out of the price summary.
    use_age_filter: bool,
    /// How many days old a listing may be before it counts as stale.
    max_age_days: u32,
    /// The "min roll" percentage (the "min score" percentage in weighted mode).
    min_pct: f32,
    /// How the checked mods are combined in a search.
    mode: MatchMode,
    /// For "at least N" matching: how many of the checked mods are needed.
    count_min: u32,
    /// Whether an item copied in game is picked up when the window gains focus.
    auto_clip: bool,
    /// Whether a pasted item is price checked straight away.
    auto_search: bool,
    /// Whether the paste box is visible. Pasting works either way; the box is hidden by default.
    show_input: bool,
    /// The currency prices are shown in: "auto" or a currency name.
    show_in: String,
    /// How many past price checks to keep.
    history_max: usize,
    /// Listings priced under this percentage of the median are treated as price fixers.
    outlier_pct: u32,
    /// How often, in minutes, exchange rates are refreshed.
    rates_refresh_min: u32,
    /// Whether slow steps are reported to the terminal.
    stall_log: bool,
    /// Whether vsync is used (takes effect on the next start).
    vsync: bool,
    /// Whether the mods of unique items start out checked (normally they start unchecked, since
    /// a unique is priced by its name).
    check_unique_mods: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            league: String::new(),
            max_listings: 20,
            use_age_filter: false,
            max_age_days: 14,
            min_pct: 85.0,
            mode: MatchMode::All,
            count_min: 3,
            auto_clip: true,
            auto_search: false,
            show_input: false,
            show_in: "auto".into(),
            history_max: HISTORY_MAX,
            outlier_pct: 40,
            rates_refresh_min: 30,
            stall_log: true,
            vsync: true,
            check_unique_mods: false,
        }
    }
}

/// Where the settings are saved: `$XDG_CONFIG_HOME` or `~/.config`, in a `vaaluate`
/// folder.
fn settings_path() -> Option<PathBuf> {
    app_dir("XDG_CONFIG_HOME", &[".config"]).map(|d| d.join("settings.json"))
}

/// Loads the saved settings, using the default for anything missing or unreadable, and
/// clamping numbers to the ranges the UI allows.
fn load_settings() -> Settings {
    let mut s = Settings::default();
    let parsed = settings_path()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|t| serde_json::from_str::<Value>(&t).ok());
    let Some(v) = parsed else { return s };
    if let Some(x) = v["league"].as_str() {
        s.league = x.to_string();
    }
    if let Some(x) = v["max_listings"].as_u64() {
        s.max_listings = (x as usize).clamp(10, 100);
    }
    if let Some(x) = v["use_age_filter"].as_bool() {
        s.use_age_filter = x;
    }
    if let Some(x) = v["max_age_days"].as_u64() {
        s.max_age_days = (x as u32).clamp(1, 90);
    }
    if let Some(x) = v["min_pct"].as_f64() {
        s.min_pct = (x as f32).clamp(50.0, 100.0);
    }
    if let Some(x) = v["mode"].as_str() {
        s.mode = MatchMode::from_key(x);
    }
    if let Some(x) = v["count_min"].as_u64() {
        s.count_min = (x as u32).clamp(1, 12);
    }
    if let Some(x) = v["auto_clip"].as_bool() {
        s.auto_clip = x;
    }
    if let Some(x) = v["auto_search"].as_bool() {
        s.auto_search = x;
    }
    if let Some(x) = v["show_input"].as_bool() {
        s.show_input = x;
    }
    if let Some(x) = v["show_in"].as_str() {
        s.show_in = x.to_string();
    }
    if let Some(x) = v["history_max"].as_u64() {
        s.history_max = (x as usize).clamp(5, 50);
    }
    if let Some(x) = v["outlier_pct"].as_u64() {
        s.outlier_pct = (x as u32).clamp(10, 90);
    }
    if let Some(x) = v["rates_refresh_min"].as_u64() {
        s.rates_refresh_min = (x as u32).clamp(10, 240);
    }
    if let Some(x) = v["stall_log"].as_bool() {
        s.stall_log = x;
    }
    if let Some(x) = v["vsync"].as_bool() {
        s.vsync = x;
    }
    if let Some(x) = v["check_unique_mods"].as_bool() {
        s.check_unique_mods = x;
    }
    s
}

/// Saves the settings. Failures are ignored; losing a preference isn't worth an error.
fn save_settings(s: &Settings) {
    let Some(path) = settings_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let v = json!({
        "league": s.league,
        "max_listings": s.max_listings,
        "use_age_filter": s.use_age_filter,
        "max_age_days": s.max_age_days,
        "min_pct": s.min_pct,
        "mode": s.mode.key(),
        "count_min": s.count_min,
        "auto_clip": s.auto_clip,
        "auto_search": s.auto_search,
        "show_input": s.show_input,
        "show_in": s.show_in,
        "history_max": s.history_max,
        "outlier_pct": s.outlier_pct,
        "rates_refresh_min": s.rates_refresh_min,
        "stall_log": s.stall_log,
        "vsync": s.vsync,
        "check_unique_mods": s.check_unique_mods,
    });
    let _ = fs::write(path, v.to_string());
}

/// Where the POESESSID cookie is saved: next to the settings, in its own file.
fn session_path() -> Option<PathBuf> {
    settings_path().map(|p| p.with_file_name("poesessid"))
}

/// Loads the saved POESESSID, or an empty string if none is saved.
fn load_session() -> String {
    session_path().and_then(|p| fs::read_to_string(p).ok()).map(|t| t.trim().to_string()).unwrap_or_default()
}

/// Saves the POESESSID, or deletes the saved copy when `value` is empty.
///
/// The cookie is as sensitive as a password: anyone who can read it can act as the account on
/// the website. It is stored as plain text, so the file is restricted to the current user
/// (permissions 600). Other programs running as the same user can still read it.
fn save_session(value: &str) {
    let Some(path) = session_path() else { return };
    let value = value.trim();
    if value.is_empty() {
        let _ = fs::remove_file(&path);
        return;
    }
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        // `mode` applies when the file is created; set the permissions again in case the file
        // already existed with looser ones.
        if let Ok(mut f) = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(&path) {
            let _ = f.write_all(value.as_bytes());
        }
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = fs::write(&path, value);
    }
}

// ───────────────────────── Price check history ─────────────────────────
// The last few items that were price checked are remembered, with the price found, so they
// can be looked at again. They are saved to disk so the list survives restarts.

/// How many past price checks are kept unless the user changes it in the settings.
const HISTORY_MAX: usize = 10;

/// One remembered price check.
#[derive(Clone)]
struct HistoryEntry {
    /// The item text exactly as pasted, so the item can be loaded again.
    text: String,
    /// Display name of the item (its name and base type).
    title: String,
    /// The item's rarity, used to colour the title.
    rarity: String,
    /// The league the check was made in.
    league: String,
    /// The price headline found at the time, e.g. "≈ 2–3 regal".
    price: String,
    /// When the check was made, as seconds since the Unix epoch.
    when: u64,
}

/// The current time as seconds since the Unix epoch.
fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Describes how long ago `then` was, in the largest sensible unit ("5 min ago").
fn ago(then: u64) -> String {
    let secs = now_secs().saturating_sub(then);
    match secs {
        0..=59 => "just now".to_string(),
        60..=3599 => format!("{} min ago", secs / 60),
        3600..=86399 => format!("{} h ago", secs / 3600),
        _ => format!("{} d ago", secs / 86400),
    }
}

/// Reads a timestamp like `2026-11-26T05:26:12Z` into seconds since the Unix epoch. Only the
/// date and time are read; the trade API sends UTC, so any fraction or zone suffix is ignored.
/// Returns `None` if the text doesn't look like a timestamp.
fn parse_iso(s: &str) -> Option<u64> {
    let num = |a: usize, b: usize| -> Option<i64> { s.get(a..b)?.parse::<i64>().ok() };
    if s.len() < 19 {
        return None;
    }
    let (y, mo, d) = (num(0, 4)?, num(5, 7)?, num(8, 10)?);
    let (h, mi, sec) = (num(11, 13)?, num(14, 16)?, num(17, 19)?);
    // Days since 1970-01-01 for a calendar date (Howard Hinnant's "days from civil").
    let y = if mo <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let doy = (153 * ((mo + 9) % 12) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    u64::try_from(days * 86400 + h * 3600 + mi * 60 + sec).ok()
}

/// Where the history is saved: `$XDG_DATA_HOME` or `~/.local/share`, in a `vaaluate`
/// folder.
fn history_path() -> Option<PathBuf> {
    app_dir("XDG_DATA_HOME", &[".local", "share"]).map(|d| d.join("history.json"))
}

/// Loads the saved history (at most `max` entries). A missing or unreadable file just gives an
/// empty history.
fn load_history(max: usize) -> Vec<HistoryEntry> {
    let Some(path) = history_path() else { return Vec::new() };
    let Ok(text) = fs::read_to_string(path) else { return Vec::new() };
    let Ok(v) = serde_json::from_str::<Value>(&text) else { return Vec::new() };
    v.as_array()
        .into_iter()
        .flatten()
        .filter_map(|e| {
            Some(HistoryEntry {
                text: e["text"].as_str()?.to_string(),
                title: e["title"].as_str()?.to_string(),
                rarity: e["rarity"].as_str().unwrap_or("").to_string(),
                league: e["league"].as_str().unwrap_or("").to_string(),
                price: e["price"].as_str().unwrap_or("").to_string(),
                when: e["when"].as_u64().unwrap_or(0),
            })
        })
        .take(max)
        .collect()
}

/// Saves the history to disk. Failures are ignored: losing the history is not worth
/// interrupting the user for.
fn save_history(history: &[HistoryEntry]) {
    let Some(path) = history_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = fs::create_dir_all(dir);
    }
    let entries: Vec<Value> = history
        .iter()
        .map(|e| {
            json!({
                "text": e.text,
                "title": e.title,
                "rarity": e.rarity,
                "league": e.league,
                "price": e.price,
                "when": e.when,
            })
        })
        .collect();
    let _ = fs::write(path, Value::Array(entries).to_string());
}

// ───────────────────────── Stall diagnostics ─────────────────────────
// If the window ever stops responding, these show which part of a frame was running. The UI
// thread records the current phase; a watchdog thread reports a phase that lasts over 2 s, and
// the UI thread reports phases that took over a quarter of a second once they finish. Output
// goes to the terminal. If a freeze happens and nothing is printed, the time was spent outside
// these phases (for example drawing to the screen or in the windowing system).

/// The phase the UI thread is in, and when it started. `None` between frames.
static PHASE: Mutex<Option<(Instant, &'static str)>> = Mutex::new(None);

/// Whether slow steps are reported. Set from the settings page; on by default.
static STALL_LOG: AtomicBool = AtomicBool::new(true);

/// Records that the UI thread is entering `label`, reporting the previous phase if it was slow.
fn phase(label: &'static str) {
    if !STALL_LOG.load(Ordering::Relaxed) {
        return;
    }
    let mut g = PHASE.lock().unwrap();
    if let Some((t, prev)) = *g {
        report_if_slow(prev, t);
    }
    *g = Some((Instant::now(), label));
}

/// Prints a warning if the phase `label`, which began at `started`, took over a quarter second.
fn report_if_slow(label: &str, started: Instant) {
    let secs = started.elapsed().as_secs_f32();
    if secs > 0.25 {
        eprintln!("[slow] '{label}' took {secs:.1}s");
    }
}

/// Records the end of the frame's work, reporting the last phase if it was slow.
fn phase_end() {
    let mut g = PHASE.lock().unwrap();
    if let Some((t, prev)) = *g {
        if STALL_LOG.load(Ordering::Relaxed) {
            report_if_slow(prev, t);
        }
    }
    *g = None;
}

/// Starts a thread that reports when the UI thread has been stuck in one phase for over 2 s.
fn spawn_watchdog() {
    thread::spawn(|| {
        let mut reported: Option<Instant> = None;
        loop {
            thread::sleep(Duration::from_millis(500));
            let current = *PHASE.lock().unwrap();
            if let Some((started, label)) = current {
                if started.elapsed() > Duration::from_secs(2)
                    && reported != Some(started)
                    && STALL_LOG.load(Ordering::Relaxed)
                {
                    eprintln!("[watchdog] the UI thread has been stuck in '{label}' for over 2 s");
                    reported = Some(started);
                }
            }
        }
    });
}

// ───────────────────────── Application state ─────────────────────────
// `App` holds everything the window needs between frames. Heavy work (network requests)
// is started on background threads; their results arrive as messages.

/// Whether `text` looks like an item copied from the game (they start with "Item Class:").
fn is_item_text(text: &str) -> bool {
    text.trim_start().starts_with("Item Class:")
}

/// All state the window keeps between frames: the pasted item, filter choices, the loaded stat
/// list and exchange rates, and the latest results.
struct App {
    client: Client,
    lim: Arc<Limiter>,
    worker: Worker,
    rx: Receiver<Msg>,

    input: String,
    item: Option<Item>,
    stats: Option<Arc<StatsDb>>,
    results: Option<Results>,
    status: String,
    busy: bool,

    /// The user's saved preferences, edited directly by the interface (see `Settings`).
    settings: Settings,
    leagues: Vec<String>,
    rates: Option<Arc<Rates>>,
    rates_for: String,
    rates_at: Option<Instant>,
    rates_loading: bool,
    rates_status: String,
    sess: String,
    /// The POESESSID as last written to disk.
    saved_sess: String,
    match_base: bool,
    use_ilvl: bool,
    ilvl_min: u32,
    use_quality: bool,
    quality_min: u32,
    corrupted: Tri,
    /// Text scale of the item preview (1.0 = normal), adjusted each frame to fit beside the
    /// filter list.
    tooltip_scale: f32,
    /// (scale, list height) of the last time the preview was too tall; stops the size from
    /// flickering (see `next_tooltip_scale`).
    tooltip_overflow: Option<(f32, f32)>,
    /// Height of the filter list beside the preview, as measured on the previous frame.
    filters_h: f32,
    /// The preferences as last written to disk.
    saved_settings: Settings,
    /// (logged in?, stat filter count, used a weighted-sum group?) of the search that is
    /// running or last ran.
    last_filters: (bool, usize, bool),
    /// The smallest filter count the API rejected as "too complex", and whether a POESESSID
    /// was in use at the time. Used to warn before the same mistake is repeated.
    complex_fail: Option<(bool, usize)>,

    /// A paste arrived during a search; check it once the running search finishes.
    search_queued: bool,
    /// When the clipboard read that is in flight started, if any.
    clip_started: Option<Instant>,
    /// Whether the settings page is shown instead of the main page.
    show_settings: bool,
    /// Whether the POESESSID is shown as text on the settings page (otherwise as dots).
    show_sess: bool,
    /// A short description of the stat list's state, for the settings page.
    stats_info: String,
    /// Past price checks, newest first (at most `history_max`).
    history: Vec<HistoryEntry>,
    /// The check currently running; added to the history when it finishes successfully.
    pending: Option<HistoryEntry>,
    was_focused: bool,
    last_clip: String,
}

impl App {
    /// Creates the app and immediately starts loading the league list and the stat list in the
    /// background.
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let (tx, rx) = channel();
        let worker = Worker { tx, ctx: cc.egui_ctx.clone() };
        // Identifies this tool to the servers it calls (they ask API clients to do so).
        let client = Client::builder()
            .user_agent(format!("{APP_NAME}/{APP_VERSION}"))
            .build()
            .expect("http client");
        let lim = Arc::new(Limiter::default());

        // The league list and the stat list don't depend on each other, so load them at the
        // same time instead of one after the other.
        {
            let (c, l, w) = (client.clone(), lim.clone(), worker.clone());
            thread::spawn(move || {
                let lg = load_leagues(&c, &l, &w);
                w.send(Msg::Leagues(lg));
            });
            spawn_stats_load(&client, &lim, &worker);
        }

        let st = load_settings();
        let sess = load_session();

        Self {
            client,
            lim,
            worker,
            rx,
            input: String::new(),
            item: None,
            stats: None,
            results: None,
            status: String::new(),
            busy: false,
            settings: st.clone(),
            rates: None,
            rates_for: String::new(),
            rates_at: None,
            rates_loading: false,
            rates_status: "waiting for league…".into(),
            leagues: Vec::new(),
            sess: sess.clone(),
            saved_sess: sess,
            match_base: true,
            use_ilvl: false,
            ilvl_min: 0,
            use_quality: false,
            quality_min: 0,
            corrupted: Tri::Any,
            search_queued: false,
            clip_started: None,
            show_settings: false,
            show_sess: false,
            stats_info: "loading…".into(),
            tooltip_scale: 1.0,
            tooltip_overflow: None,
            filters_h: 0.0,
            saved_settings: st.clone(),
            last_filters: (false, 0, false),
            complex_fail: None,
            history: load_history(st.history_max),
            pending: None,
            was_focused: false,
            last_clip: String::new(),
        }
    }

    /// Sets each mod's and pseudo total's minimum to the "min roll" percentage of the item's own
    /// value, rounded down.
    fn apply_pct(&mut self) {
        let pct = self.settings.min_pct as f64 / 100.0;
        if let Some(it) = &mut self.item {
            for m in &mut it.mods {
                m.min = (m.avg * pct).floor();
            }
            for p in &mut it.pseudos {
                p.min = (p.total * pct).floor();
            }
        }
    }

    /// Re-reads the pasted text and resets the filter controls to sensible defaults for that item
    /// (for example, copying whether it is corrupted).
    fn reparse(&mut self) {
        self.item = parse_item(&self.input, self.stats.as_deref());
        self.results = None;
        self.tooltip_overflow = None; // a different item has different heights
        self.apply_unique_default();
        if let Some(it) = &self.item {
            let cat = category_for(&it.class);
            self.match_base = match it.rarity.as_str() {
                "Rare" => cat.is_none(),
                "Magic" => false,
                _ => true,
            };
            self.use_ilvl = false;
            self.ilvl_min = it.ilvl.unwrap_or(0);
            self.use_quality = false;
            self.quality_min = it.quality.unwrap_or(0);
            self.corrupted = match it.rarity.as_str() {
                "Rare" | "Magic" | "Normal" | "Unique" => if it.corrupted { Tri::Yes } else { Tri::No },
                _ => Tri::Any,
            };
        }
        self.apply_pct();
    }

    /// Makes `text` the current item: remembers it as the last clipboard text (so the same text
    /// isn't loaded twice), shows it in the paste box, and parses it.
    fn load_item_text(&mut self, text: String) {
        self.last_clip = text.clone();
        self.input = text;
        self.reparse();
    }

    /// Starts a price check for a freshly pasted item if "search automatically on paste" is on.
    /// It needs the stat list (otherwise no mods could be matched yet). If a search is already
    /// running, the new one is queued and starts when that one finishes, so searches never
    /// overlap and the newest paste always wins.
    fn maybe_auto_search(&mut self) {
        if !self.settings.auto_search || self.item.is_none() || self.stats.is_none() {
            return;
        }
        if self.busy {
            self.search_queued = true;
        } else {
            self.start_search();
        }
    }

    /// Accepts text pasted with Ctrl+V. Only text that looks like a copied item (it starts with
    /// "Item Class:") is used; anything else leaves the current item alone and says so.
    fn accept_pasted(&mut self, text: &str) {
        if is_item_text(text) {
            self.load_item_text(text.to_string());
            self.status = "Item pasted".into();
            self.maybe_auto_search();
        } else {
            self.status = "That text isn't a copied item (it should start with \"Item Class:\")".into();
        }
    }

    /// Starts reading the clipboard in the background; see `apply_clipboard` for what happens
    /// with the text. `force` uses the text even if it hasn't changed since the last read.
    fn read_clipboard(&mut self, force: bool) {
        // Reading the clipboard can block for seconds while the program that owns it (often the
        // game) is busy, which would freeze the window and make the desktop report "not
        // responding". So it is read on a worker thread and the text arrives as a message.
        if let Some(t) = self.clip_started {
            if t.elapsed() < Duration::from_secs(10) {
                return; // a read is already in flight (if it hangs, try again after 10 s)
            }
        }
        self.clip_started = Some(Instant::now());
        let w = self.worker.clone();
        thread::spawn(move || {
            let text = arboard::Clipboard::new().and_then(|mut c| c.get_text()).unwrap_or_default();
            w.send(Msg::Clipboard(text, force));
        });
    }

    /// Uses clipboard text that arrived from `read_clipboard`: if it is an item (it starts with
    /// "Item Class:") and is new, it replaces the current item. Other text is ignored so copying
    /// code or notes doesn't replace the item.
    fn apply_clipboard(&mut self, text: String, force: bool) {
        if is_item_text(&text) && (force || text != self.last_clip) {
            self.load_item_text(text);
            self.maybe_auto_search();
        }
    }

    /// Sets which mods start checked on the current item if it is a unique: all of the usual
    /// searchable kinds when "check unique mods" is on, none when it is off. Other rarities are
    /// left alone because their defaults don't depend on this setting.
    fn apply_unique_default(&mut self) {
        let on = self.settings.check_unique_mods;
        if let Some(it) = &mut self.item {
            if it.rarity == "Unique" {
                for m in &mut it.mods {
                    m.enabled = on
                        && m.id.is_some()
                        && matches!(m.kind.as_str(), "explicit" | "fractured" | "desecrated" | "crafted");
                }
            }
        }
    }

    /// Throws away the cached stat list and downloads it again. Mods can't be matched until it
    /// arrives, so the current item is re-read once it does.
    fn reload_stats(&mut self) {
        if let Some(p) = cache_path() {
            let _ = fs::remove_file(p);
        }
        self.stats = None;
        self.stats_info = "loading…".into();
        self.reparse();
        spawn_stats_load(&self.client, &self.lim, &self.worker);
    }

    /// Puts the settings shown on the settings page back to their defaults. The league, filters
    /// and POESESSID are left alone.
    fn reset_page_settings(&mut self) {
        let d = Settings::default();
        self.settings.auto_clip = d.auto_clip;
        self.settings.auto_search = d.auto_search;
        self.settings.history_max = d.history_max;
        self.settings.outlier_pct = d.outlier_pct;
        self.settings.rates_refresh_min = d.rates_refresh_min;
        self.settings.stall_log = d.stall_log;
        self.settings.vsync = d.vsync;
        self.settings.check_unique_mods = d.check_unique_mods;
        self.apply_unique_default();
    }

    /// Draws the settings page: preferences that aren't needed while pricing items. Changes take
    /// effect straight away (except vsync) and are saved automatically.
    fn settings_page(&mut self, ui: &mut egui::Ui) {
        let heading = |t: &str| RichText::new(t.to_string()).strong().color(ACCENT);
        let path_text = |p: Option<PathBuf>| p.map(|p| p.display().to_string()).unwrap_or_else(|| "(unavailable)".into());

        card(ui, |ui| {
            ui.label(heading("Account"));
            ui.label(muted("The POESESSID cookie makes the trade API treat your searches as logged in. Weighted-sum searches need it, and it raises the limit on how many filters a search may have."));
            ui.horizontal_wrapped(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.sess)
                        .password(!self.show_sess)
                        .hint_text("paste your POESESSID")
                        .desired_width(280.0),
                );
                ui.checkbox(&mut self.show_sess, "Show");
                if ui.button("Forget").clicked() {
                    self.sess.clear();
                }
            });
            ui.label(muted(format!(
                "Saved as plain text in {}, readable only by your user. Treat it like a password; logging out of the website invalidates it.",
                path_text(session_path())
            )));
        });

        card(ui, |ui| {
            ui.label(heading("Clipboard"));
            ui.checkbox(&mut self.settings.auto_clip, "Auto-read clipboard on focus");
            ui.label(muted("When you click back to this window, an item you just copied is picked up automatically."));
            ui.add_space(4.0);
            ui.checkbox(&mut self.settings.auto_search, "Search automatically on paste");
            ui.label(muted("A pasted item is price checked straight away, using the current match settings. If a search is already running, the new item waits for its turn."));
        });

        card(ui, |ui| {
            ui.label(heading("Item defaults"));
            if ui.checkbox(&mut self.settings.check_unique_mods, "Check the mods on unique items by default").changed() {
                self.apply_unique_default();
            }
            ui.label(muted("Unique items are normally priced by name alone, so their mods start unchecked. Turn this on to start with them checked, which narrows the search to copies with similar rolls. It applies to the item currently loaded as well."));
        });

        card(ui, |ui| {
            ui.label(heading("History"));
            ui.horizontal_wrapped(|ui| {
                ui.label("Keep the last");
                ui.add(egui::DragValue::new(&mut self.settings.history_max).range(5..=50));
                ui.label("price checks");
                if ui.button(format!("Clear history ({})", self.history.len())).clicked() {
                    self.history.clear();
                    save_history(&self.history);
                }
            });
        });

        card(ui, |ui| {
            ui.label(heading("Prices"));
            ui.horizontal_wrapped(|ui| {
                ui.label("Flag listings priced below");
                ui.add(egui::DragValue::new(&mut self.settings.outlier_pct).range(10..=90).suffix("%"));
                ui.label("of the median as price fixers");
            });
            ui.label(muted("Flagged listings are struck through and left out of the price estimate. This needs at least 5 listings."));
            ui.add_space(4.0);
            ui.horizontal_wrapped(|ui| {
                ui.label("Refresh exchange rates every");
                ui.add(egui::DragValue::new(&mut self.settings.rates_refresh_min).range(10..=240).suffix(" min"));
                if ui.button("Refresh now").clicked() {
                    self.rates_for.clear(); // makes the next frame fetch them again
                }
            });
            ui.label(muted(format!("Exchange rates: {}", self.rates_status)));
        });

        card(ui, |ui| {
            ui.label(heading("Trade stat list"));
            ui.label(muted(format!("Status: {}", self.stats_info)));
            ui.horizontal_wrapped(|ui| {
                if ui.button("Refresh stat list").clicked() {
                    self.reload_stats();
                }
                ui.label(muted("Use this after a game patch adds or changes mods."));
            });
        });

        card(ui, |ui| {
            ui.label(heading("Display and diagnostics"));
            ui.checkbox(&mut self.settings.vsync, "Vsync (takes effect after a restart)");
            ui.label(muted("Limits drawing to the screen's refresh rate. If the window ever freezes on Wayland while it is on another workspace, try turning this off."));
            ui.add_space(4.0);
            ui.checkbox(&mut self.settings.stall_log, "Print slow-step warnings to the terminal");
            ui.label(muted("Reports any step of the app that takes over a quarter of a second, to help track down freezes."));
        });

        card(ui, |ui| {
            ui.label(heading("Saved data"));
            ui.label(muted(format!("Settings: {}", path_text(settings_path()))));
            ui.label(muted(format!("History: {}", path_text(history_path()))));
            ui.label(muted(format!("Stat list cache: {}", path_text(cache_path()))));
            ui.add_space(4.0);
            if ui.button("Reset these settings to defaults").clicked() {
                self.reset_page_settings();
            }
        });
    }

    /// Adds a finished check to the history. Checking the same item again replaces its old
    /// entry, so each item appears once, at the top. The list is saved after every change.
    fn push_history(&mut self, entry: HistoryEntry) {
        self.history.retain(|h| h.text != entry.text);
        self.history.insert(0, entry);
        self.history.truncate(self.settings.history_max);
        save_history(&self.history);
    }

    /// Starts a price check on a worker thread so the window stays responsive.
    fn start_search(&mut self) {
        let Some(item) = self.item.clone() else { return };
        let weighted = self.settings.mode == MatchMode::Weighted && weighted_group(&item, self.settings.min_pct as f64).is_some();
        self.last_filters = (!self.sess.trim().is_empty(), stat_filter_count(&item), weighted);
        self.pending = Some(HistoryEntry {
            text: self.input.clone(),
            title: String::new(), // filled in from the results
            rarity: item.rarity.clone(),
            league: self.settings.league.clone(),
            price: String::new(),
            when: now_secs(),
        });
        self.busy = true;
        self.status = "Searching…".into();
        let opts = Opts {
            max_listings: self.settings.max_listings,
            league: self.settings.league.clone(),
            sess: self.sess.clone(),
            match_base: self.match_base,
            use_ilvl: self.use_ilvl,
            ilvl_min: self.ilvl_min,
            use_quality: self.use_quality,
            quality_min: self.quality_min,
            corrupted: self.corrupted,
            mode: self.settings.mode,
            count_min: self.settings.count_min,
            score_pct: self.settings.min_pct as f64,
            outlier_frac: self.settings.outlier_pct as f64 / 100.0,
            max_age_secs: if self.settings.use_age_filter { Some(self.settings.max_age_days as u64 * 86400) } else { None },
        };
        let rates = self.rates.clone();
        let (c, l, w) = (self.client.clone(), self.lim.clone(), self.worker.clone());
        thread::spawn(move || {
            let r = run_search(&c, &l, &w, &item, &opts, rates);
            w.send(Msg::Results(r));
        });
    }

    /// Starts loading exchange rates for the selected league in the background. Old rates are
    /// cleared first if the league changed, so rates from another league are never used.
    fn start_rates_fetch(&mut self) {
        if self.settings.league.is_empty() || self.rates_loading {
            return;
        }
        if self.rates_for != self.settings.league {
            self.rates = None;
        }
        self.rates_loading = true;
        self.rates_for = self.settings.league.clone();
        self.rates_status = "loading…".into();
        let league = self.settings.league.clone();
        let (c, l, w) = (self.client.clone(), self.lim.clone(), self.worker.clone());
        thread::spawn(move || {
            let r = load_rates(&c, &l, &w, &league);
            w.send(Msg::Rates(league, r));
        });
    }
}

// ───────────────────────── Look & feel ─────────────────────────
// Colours, fonts, and small drawing helpers shared across the interface.

const ACCENT: Color32 = Color32::from_rgb(214, 168, 90);
const PANEL: Color32 = Color32::from_rgb(24, 24, 29);
const CARD: Color32 = Color32::from_rgb(33, 33, 40);
const MUTED: Color32 = Color32::from_rgb(138, 138, 150);

/// Installs the dark theme: colours, rounded corners, spacing and font sizes. Runs at startup
/// and again if the active style is ever reset.
fn apply_theme(ctx: &egui::Context) {
    use egui::{CornerRadius, FontFamily, FontId, Stroke, TextStyle};
    // Use the dark theme whatever the system's setting is, then restyle it below.
    ctx.set_theme(egui::Theme::Dark);
    let mut style = (*ctx.global_style()).clone();
    let mut v = egui::Visuals::dark();

    v.panel_fill = PANEL;
    v.window_fill = PANEL;
    v.faint_bg_color = Color32::from_rgb(38, 38, 46);
    v.extreme_bg_color = Color32::from_rgb(18, 18, 22);
    v.selection.bg_fill = ACCENT.gamma_multiply(0.55);
    v.selection.stroke = Stroke::new(1.0_f32, ACCENT);
    v.hyperlink_color = ACCENT;

    let r = CornerRadius::same(6);
    for w in [
        &mut v.widgets.noninteractive,
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        w.corner_radius = r;
    }
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(52, 52, 60));
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(205, 205, 212));
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, Color32::from_rgb(212, 212, 218));
    v.widgets.inactive.bg_fill = Color32::from_rgb(48, 48, 57);
    v.widgets.inactive.weak_bg_fill = Color32::from_rgb(48, 48, 57);
    v.widgets.hovered.bg_fill = Color32::from_rgb(62, 62, 74);
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(62, 62, 74);
    v.widgets.hovered.bg_stroke = Stroke::new(1.0_f32, ACCENT.gamma_multiply(0.7));
    v.widgets.active.bg_fill = Color32::from_rgb(76, 76, 90);
    v.widgets.active.weak_bg_fill = Color32::from_rgb(76, 76, 90);
    style.visuals = v;

    style.spacing.item_spacing = egui::vec2(8.0, 7.0);
    style.spacing.button_padding = egui::vec2(10.0, 5.0);
    style.spacing.interact_size.y = 26.0;

    style.text_styles = [
        (TextStyle::Heading, FontId::new(22.0, FontFamily::Proportional)),
        (TextStyle::Body, FontId::new(15.0, FontFamily::Proportional)),
        (TextStyle::Button, FontId::new(15.0, FontFamily::Proportional)),
        (TextStyle::Small, FontId::new(12.5, FontFamily::Proportional)),
        (TextStyle::Monospace, FontId::new(14.0, FontFamily::Monospace)),
    ]
    .into();
    ctx.set_global_style(style);
}

/// Draws a rounded panel and runs `add` inside it; used to group related controls.
fn card<R>(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    egui::Frame::new()
        .fill(CARD)
        .stroke(egui::Stroke::new(1.0_f32, Color32::from_rgb(52, 52, 60)))
        .corner_radius(egui::CornerRadius::same(10))
        .inner_margin(egui::Margin::same(14))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// Text in the dim secondary colour.
fn muted(t: impl Into<String>) -> RichText {
    RichText::new(t.into()).color(MUTED)
}

/// Text colour for an item's rarity, matching the game's own colours.
fn rarity_color(r: &str) -> Color32 {
    match r {
        "Unique" => Color32::from_rgb(222, 124, 52),
        "Rare" => Color32::from_rgb(255, 232, 120),
        "Magic" => Color32::from_rgb(140, 150, 255),
        "Currency" => Color32::from_rgb(190, 175, 140),
        _ => Color32::from_rgb(225, 225, 230),
    }
}

/// Colour for a mod's kind tag (implicit, rune, ...).
fn kind_color(k: &str) -> Color32 {
    match k {
        "implicit" => Color32::from_rgb(130, 170, 220),
        "rune" => Color32::from_rgb(230, 140, 90),
        "enchant" => Color32::from_rgb(150, 200, 255),
        "fractured" => Color32::from_rgb(200, 170, 110),
        "desecrated" => Color32::from_rgb(120, 200, 140),
        "crafted" => Color32::from_rgb(160, 160, 255),
        _ => MUTED,
    }
}

/// Colour for a price, chosen by its currency so the more valuable currencies stand out.
fn price_color(p: &str) -> Color32 {
    match p.split_whitespace().nth(1).unwrap_or("") {
        "divine" => Color32::from_rgb(255, 215, 120),
        "exalted" => Color32::from_rgb(235, 230, 170),
        "chaos" => Color32::from_rgb(240, 150, 90),
        "mirror" => Color32::from_rgb(120, 225, 235),
        _ => Color32::from_rgb(215, 215, 222),
    }
}

// ───────────────────────── Item preview card ─────────────────────────
// Draws the pasted item in the style of the game's tooltip.

/// Background of the preview's name bar: a dark tint of the rarity colour.
fn header_fill(r: &str) -> Color32 {
    match r {
        "Unique" => Color32::from_rgb(58, 34, 14),
        "Rare" => Color32::from_rgb(52, 48, 18),
        "Magic" => Color32::from_rgb(22, 26, 62),
        _ => Color32::from_rgb(34, 34, 36),
    }
}

/// Draws one line of the item preview. Property lines ("Armour: 120") get a grey label and a
/// bright value, mod lines are coloured by kind, and "Corrupted" is red.
fn tooltip_line(ui: &mut egui::Ui, raw: &str) {
    use egui::text::{LayoutJob, TextFormat};
    let t = raw.trim();
    if t == "Corrupted" || t == "Unidentified" {
        ui.label(RichText::new(t).color(Color32::from_rgb(210, 60, 60)));
        return;
    }

    let parts = normalize(t);
    let augmented = parts.augmented;
    let kind = (parts.kind != "explicit").then(|| parts.kind.clone());
    let s = parts.shown;
    let font = egui::TextStyle::Body.resolve(ui.style()); // follows the card's text scale
    let fmt = |c: Color32| TextFormat { font_id: font.clone(), color: c, ..Default::default() };

    // A "Name: value" line is an item property or requirement, not a mod. Tagged mod lines,
    // such as "(implicit)" ones, are excluded because they can legitimately contain a colon.
    if kind.is_none() {
        if let Some((k, v)) = s.split_once(':') {
            if k.len() <= 28 && !v.trim().is_empty() {
                let mut job = LayoutJob::default();
                job.append(&format!("{k}: "), 0.0, fmt(Color32::from_rgb(127, 127, 127)));
                let vc = if augmented { Color32::from_rgb(136, 136, 255) } else { Color32::from_rgb(235, 235, 240) };
                job.append(v.trim(), 0.0, fmt(vc));
                ui.label(job);
                return;
            }
        }
    }

    let c = match kind.as_deref() {
        Some("implicit") => Color32::from_rgb(150, 160, 255),
        Some("rune") => Color32::from_rgb(240, 160, 100),
        Some("enchant") | Some("crafted") => Color32::from_rgb(184, 218, 242),
        Some("fractured") => Color32::from_rgb(190, 160, 100),
        Some("desecrated") => Color32::from_rgb(120, 200, 140),
        _ => Color32::from_rgb(136, 136, 255), // untagged lines are regular explicit mods, drawn in the game's magic-mod blue
    };
    ui.label(RichText::new(s).color(c));
}

/// Decides the item preview's text scale for the next frame so that its height matches
/// `target` (the height of the filter list beside it). `card_h` is the card's natural height,
/// before any padding is added to stretch it.
///
/// The scale moves in small fixed steps, and the rules are deliberately lopsided so the size
/// can't flicker between two values:
/// - If the card is too tall, shrink at once to the step that should fit (at least one step),
///   and remember in `overflow` which scale was too big and for what target height.
/// - If the card is shorter, grow one step only when the predicted taller card would still
///   fit, and never back up to a scale already known to overflow for (about) the same target.
///   Text heights are rounded to whole pixels, so the real height can differ a little from the
///   prediction; remembering the failure is what stops a grow/shrink cycle.
fn next_tooltip_scale(scale: f32, card_h: f32, target: f32, overflow: &mut Option<(f32, f32)>) -> f32 {
    const STEP: f32 = 0.025;
    const GROW_MARGIN: f32 = 4.0; // pixels of spare room required before growing
    if card_h <= 0.0 || target <= 0.0 {
        return scale;
    }
    if card_h > target + 1.0 && scale > TOOLTIP_MIN_SCALE {
        *overflow = Some((scale, target));
        let fitted = ((scale * target / card_h) / STEP).floor() * STEP;
        return fitted.min(scale - STEP).clamp(TOOLTIP_MIN_SCALE, 1.0);
    }
    if scale < 1.0 {
        let next = (scale + STEP).min(1.0);
        let blocked = matches!(*overflow, Some((s, t)) if next >= s - 0.001 && (target - t).abs() < 4.0);
        if !blocked && card_h * next / scale + GROW_MARGIN <= target {
            return next;
        }
    }
    scale
}

/// Draws the whole preview card: a rarity-coloured name bar, then the item's sections
/// separated by thin rules. `scale` shrinks or restores the text size (1.0 = normal), and
/// `fill_to` pads a shorter card down to that height. Returns the card's natural height (before
/// any padding) so the caller can fit it to its surroundings.
fn item_tooltip(ui: &mut egui::Ui, item: &Item, scale: f32, fill_to: Option<f32>) -> f32 {
    let col = rarity_color(&item.rarity);
    let outer = egui::Frame::new()
        .fill(Color32::from_rgb(12, 11, 10))
        .stroke(egui::Stroke::new(1.5_f32, col.gamma_multiply(0.8)))
        .corner_radius(egui::CornerRadius::same(4))
        .show(ui, |ui| {
            // Scale all text and the vertical gaps inside this card only (the style change
            // applies to this card's child UI, not to the rest of the window).
            {
                let style = ui.style_mut();
                for font in style.text_styles.values_mut() {
                    font.size *= scale;
                }
                style.spacing.item_spacing.y *= scale;
            }
            ui.set_width(ui.available_width());
            egui::Frame::new()
                .fill(header_fill(&item.rarity))
                .inner_margin(egui::Margin::symmetric(10, 8))
                .show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    ui.vertical_centered(|ui| {
                        if let Some(n) = &item.name {
                            ui.label(RichText::new(n).size(18.0 * scale).strong().color(col));
                        }
                        let base_size = if item.name.is_some() { 16.0 } else { 18.0 };
                        ui.label(RichText::new(&item.base).size(base_size * scale).strong().color(col));
                    });
                });
            egui::Frame::new().inner_margin(egui::Margin::symmetric(10, 6)).show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.vertical_centered(|ui| {
                    let mut shown = 0;
                    for sec in item.sections.iter().skip(1) {
                        let lines: Vec<&String> =
                            sec.iter().filter(|l| !l.starts_with('{') && !l.starts_with('}')).collect();
                        if lines.is_empty() {
                            continue;
                        }
                        if shown > 0 {
                            ui.add(egui::Separator::default().spacing(6.0 * scale));
                        }
                        for l in lines {
                            tooltip_line(ui, l);
                        }
                        shown += 1;
                    }
                });
            });

            // The card's natural height (plus its 3 px border). If a target height is given and
            // the card is shorter, pad the bottom so the card ends level with the list beside it.
            let natural = ui.min_rect().height();
            if let Some(h) = fill_to {
                if natural + 3.0 < h {
                    ui.add_space(h - 3.0 - natural);
                }
            }
            natural + 3.0
        });
    outer.inner
}

impl eframe::App for App {
    /// Runs before each frame is drawn: applies messages from worker threads, starts background
    /// loads when they are needed, saves changed settings, and handles pasting and clipboard
    /// reading. It draws nothing, so it can also run when the window is hidden.
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        STALL_LOG.store(self.settings.stall_log, Ordering::Relaxed);
        phase("messages");
        if ctx.global_style().visuals.panel_fill != PANEL {
            apply_theme(ctx);
        }
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Status(s) => self.status = s,
                Msg::Stats(Ok(db)) => {
                    // Diagnostics for matching problems; only run when POE2_DEBUG is set.
                    if std::env::var_os("POE2_DEBUG").is_some() {
                        let mut life: Vec<&String> = db.keys().filter(|k| k.contains("maximum life")).collect();
                        life.sort();
                        eprintln!("[stats] {} texts; keys containing 'maximum life': {:?}", db.len(), &life[..life.len().min(8)]);
                        let n_local = db.values().filter(|v| v.iter().any(|e| e.2)).count();
                        let mut ev: Vec<String> = db
                            .iter()
                            .filter(|(k, _)| k.contains("evasion rating") && k.starts_with("# to"))
                            .map(|(k, v)| {
                                let ids: Vec<String> = v
                                    .iter()
                                    .map(|e| format!("{}:{}{}", e.0, e.1, if e.2 { " (local)" } else { "" }))
                                    .collect();
                                format!("{k} -> {ids:?}")
                            })
                            .collect();
                        ev.sort();
                        eprintln!("[stats] {n_local} texts have a (Local) variant; evasion entries: {ev:?}");
                    }
                    self.stats_info = format!("loaded ({} distinct stat texts)", db.len());
                    self.stats = Some(Arc::new(db));
                    self.status = "Stat list ready".into();
                    self.reparse();
                }
                Msg::Leagues(Ok(ids)) => {
                    if !ids.contains(&self.settings.league) {
                        self.settings.league = ids[0].clone();
                    }
                    self.leagues = ids;
                }
                Msg::Leagues(Err(e)) => {
                    if self.settings.league.is_empty() {
                        self.settings.league = "Standard".into();
                    }
                    self.status = format!("League list failed ({e}); type a league name");
                }
                Msg::Rates(league, r) => {
                    self.rates_loading = false;
                    self.rates_at = Some(Instant::now());
                    if league == self.settings.league {
                        match r {
                            Ok(r) => {
                                self.rates_status = "poe.ninja (hourly)".into();
                                self.rates = Some(Arc::new(r));
                            }
                            Err(e) => {
                                self.rates_status = format!("unavailable: {e}");
                                self.rates = None;
                            }
                        }
                    }
                }
                Msg::Clipboard(text, force) => {
                    self.clip_started = None;
                    self.apply_clipboard(text, force);
                }
                Msg::Stats(Err(e)) => {
                    self.stats_info = format!("failed to load: {e}");
                    self.status = format!("Stat list failed: {e}");
                }
                Msg::Results(r) => {
                    self.busy = false;
                    match r {
                        Ok(r) => {
                            self.status = format!("{} total listings", r.total);
                            if let Some(mut entry) = self.pending.take() {
                                entry.title = r.title.clone();
                                entry.price = summary_headline(&r, "auto").unwrap_or_else(|| {
                                    if r.listings.is_empty() { "no listings".into() } else { "no price".into() }
                                });
                                self.push_history(entry);
                            }
                            self.results = Some(r);
                        }
                        Err(e) => {
                            self.pending = None;
                            if e.contains("too complex") {
                                let (logged_in, n, weighted) = self.last_filters;
                                if weighted && !logged_in {
                                    // Even a single-mod weighted search is refused when logged out, so
                                    // the filter count isn't the cause; the weighted group itself is.
                                    self.status = "Error: weighted-sum searches are refused as \"too complex\" unless you are logged in. Enter your POESESSID, or switch Match to \"At least N mods\".".into();
                                } else {
                                    // Remember the smallest count that failed (per login state) so the
                                    // filter panel can warn about it next time.
                                    self.complex_fail = match self.complex_fail {
                                        Some((hc, old)) if hc == logged_in => Some((hc, old.min(n))),
                                        _ => Some((logged_in, n)),
                                    };
                                    self.status = format!(
                                        "Error: the trade API says this search is too complex ({n} stat filters). Uncheck some mods or totals{}.",
                                        if logged_in { "" } else { ", or enter your POESESSID (logged-in accounts get a higher limit)" }
                                    );
                                }
                            } else {
                                self.status = format!("Error: {e}");
                            }
                            self.results = None;
                        }
                    }
                    // An item was pasted while this search was running: check the newest one now.
                    if self.search_queued {
                        self.search_queued = false;
                        self.start_search();
                    }
                }
            }
        }

        phase("saving");
        if self.history.len() > self.settings.history_max {
            self.history.truncate(self.settings.history_max);
            save_history(&self.history);
        }
        // Save changed preferences, but not while the mouse button is held (dragging a slider
        // would otherwise write the file on every frame).
        if self.settings != self.saved_settings && !ctx.input(|i| i.pointer.any_down()) {
            save_settings(&self.settings);
            self.saved_settings = self.settings.clone();
        }
        // The POESESSID is saved the same way, in its own file.
        if self.sess != self.saved_sess {
            save_session(&self.sess);
            self.saved_sess = self.sess.clone();
        }

        phase("rates");
        let stale = self.rates_at.map_or(false, |t| t.elapsed() > Duration::from_secs(self.settings.rates_refresh_min as u64 * 60));
        if !self.settings.league.is_empty() && !self.rates_loading && (self.rates_for != self.settings.league || stale) {
            self.start_rates_fetch();
        }

        phase("paste");
        // Ctrl+V works even while the paste box is hidden: egui reports it as a Paste event, and
        // when no text field has keyboard focus nothing else would consume it.
        if !ctx.egui_wants_keyboard_input() {
            let pasted = ctx.input(|i| {
                i.events.iter().find_map(|e| match e {
                    egui::Event::Paste(t) => Some(t.clone()),
                    _ => None,
                })
            });
            if let Some(t) = pasted {
                self.accept_pasted(&t);
            }
        }

        phase("clipboard");
        let focused = ctx.input(|i| i.viewport().focused.unwrap_or(false));
        if focused && !self.was_focused && self.settings.auto_clip {
            self.read_clipboard(false);
        }
        self.was_focused = focused;
        phase_end();
    }

    /// Draws the window, then carries out whatever the buttons asked for. Clicks only set flags
    /// while drawing; the actions run afterwards, so the drawing code never needs to borrow the
    /// app mutably twice.
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        phase("draw");
        let mut do_search = false;
        let mut do_reparse = false;
        let mut do_pct = false;
        let mut do_clip = false;
        let mut open_url = false;
        let mut do_clear = false;
        let mut history_action: Option<(usize, bool)> = None; // (entry, check again straight away)
        let mut clear_history = false;

        egui::CentralPanel::default()
            .frame(egui::Frame::central_panel(ui.style()).inner_margin(egui::Margin::same(16)))
            .show(ui, |ui| {
                egui::ScrollArea::vertical().id_salt("page").auto_shrink([false, false]).show(ui, |ui| {
                    ui.horizontal(|ui| {
                        let title = if self.show_settings { "Settings" } else { DISPLAY_NAME };
                        ui.label(RichText::new(title).size(24.0).strong().color(ACCENT));
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            let label = if self.show_settings { "Back to prices" } else { "Settings" };
                            if ui.button(label).clicked() {
                                self.show_settings = !self.show_settings;
                            }
                        });
                    });
                    ui.add_space(2.0);
                    if self.show_settings {
                        self.settings_page(ui);
                        return;
                    }

                    // ── Input card: league, exchange-rate status, paste buttons and the paste box ──
                    let changed = card(ui, |ui| {
                        egui::Grid::new("settings").num_columns(2).spacing([14.0, 8.0]).show(ui, |ui| {
                            ui.label(muted("League"));
                            if self.leagues.is_empty() {
                                ui.add(egui::TextEdit::singleline(&mut self.settings.league).desired_width(180.0));
                            } else {
                                egui::ComboBox::from_id_salt("league")
                                    .selected_text(self.settings.league.clone())
                                    .show_ui(ui, |ui| {
                                        for l in &self.leagues {
                                            ui.selectable_value(&mut self.settings.league, l.clone(), l.as_str());
                                        }
                                    });
                            }
                            ui.end_row();
                            ui.label(muted("Exchange rates"));
                            ui.label(muted(self.rates_status.clone()));
                            ui.end_row();
                        });
                        ui.horizontal_wrapped(|ui| {
                            if ui.button("Paste from clipboard").clicked() {
                                do_clip = true;
                            }
                            if ui.button("Clear").clicked() {
                                do_clear = true;
                            }
                            let toggle = if self.settings.show_input { "Hide item text" } else { "Show item text" };
                            if ui.button(toggle).clicked() {
                                self.settings.show_input = !self.settings.show_input;
                            }
                        });
                        if !self.settings.show_input {
                            ui.label(muted(
                                "Item text is hidden. Copy an item in game (Ctrl+C), then click this window or press Ctrl+V here.",
                            ));
                            return false;
                        }
                        egui::ScrollArea::vertical()
                            .id_salt("input_scroll")
                            .max_height(INPUT_MAX_HEIGHT)
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                ui.add(
                                    egui::TextEdit::multiline(&mut self.input)
                                        .desired_rows(5)
                                        .desired_width(f32::INFINITY)
                                        .hint_text("Paste item text here (Ctrl+C over an item in game)"),
                                )
                            })
                            .inner
                            .changed()
                    });
                    if changed {
                        do_reparse = true;
                    }

                    // ── Item card: preview (beside the filters when wide, above them when narrow) and filters ──
                    if let Some(item) = self.item.as_mut() {
                        card(ui, |ui| {
                            let avail = ui.available_width();
                            let wide = avail >= 760.0;
                            let left_w = (avail * 0.38).clamp(250.0, 320.0);
                            let right_w = (avail - left_w - 14.0).max(200.0);

                            let mut filters = |ui: &mut egui::Ui, item: &mut Item| {
                                let can_base = item.rarity != "Magic" && category_for(&item.class).is_some();
                                ui.horizontal_wrapped(|ui| {
                                    ui.add_enabled(can_base, egui::Checkbox::new(&mut self.match_base, "Match base"));
                                    ui.checkbox(&mut self.use_ilvl, "ilvl ≥");
                                    ui.add_enabled(self.use_ilvl, egui::DragValue::new(&mut self.ilvl_min).range(0..=100));
                                    ui.checkbox(&mut self.use_quality, "quality ≥");
                                    ui.add_enabled(self.use_quality, egui::DragValue::new(&mut self.quality_min).range(0..=30));
                                    ui.label(muted("Corrupted"));
                                    egui::ComboBox::from_id_salt("corrupted")
                                        .selected_text(self.corrupted.label())
                                        .show_ui(ui, |ui| {
                                            for t in [Tri::Any, Tri::Yes, Tri::No] {
                                                ui.selectable_value(&mut self.corrupted, t, t.label());
                                            }
                                        });
                                });
                                ui.add_space(4.0);

                                if self.stats.is_none() {
                                    ui.label(muted("Waiting for the stat list to load before mods can be matched…"));
                                } else if item.mods.is_empty() {
                                    ui.label(muted("No mods found."));
                                } else {
                                    let slider_label = if self.settings.mode == MatchMode::Weighted { "min score" } else { "min roll" };
                                    if ui
                                        .add(egui::Slider::new(&mut self.settings.min_pct, 50.0..=100.0).suffix("%").text(slider_label))
                                        .changed()
                                    {
                                        do_pct = true;
                                    }
                                    let n_checked = checked_mod_count(item);
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(muted("Match"));
                                        egui::ComboBox::from_id_salt("match_mode")
                                            .selected_text(self.settings.mode.label())
                                            .show_ui(ui, |ui| {
                                                for m in [MatchMode::All, MatchMode::AtLeast, MatchMode::Weighted] {
                                                    ui.selectable_value(&mut self.settings.mode, m, m.label());
                                                }
                                            });
                                        if self.settings.mode == MatchMode::AtLeast {
                                            ui.add(egui::DragValue::new(&mut self.settings.count_min).range(1..=12));
                                        }
                                    });
                                    let note = match self.settings.mode {
                                        MatchMode::All => format!("All {n_checked} checked mods are required."),
                                        MatchMode::AtLeast if n_checked < 2 => {
                                            "Check at least 2 mods to use this.".to_string()
                                        }
                                        MatchMode::AtLeast if self.settings.count_min as usize >= n_checked => {
                                            format!("Any {n_checked} of {n_checked}: that's all of them.")
                                        }
                                        MatchMode::AtLeast => {
                                            format!("At least {} of the {n_checked} checked mods.", self.settings.count_min)
                                        }
                                        MatchMode::Weighted => {
                                            let total = total_importance(item);
                                            format!(
                                                "Weights set how much each checked item counts. Results need {:.0}% of this item's score ({:.1} points); a better roll on one mod can make up for a weaker one.",
                                                self.settings.min_pct, total
                                            )
                                        }
                                    };
                                    ui.label(muted(note));
                                    if self.settings.mode == MatchMode::Weighted && self.sess.trim().is_empty() {
                                        ui.label(
                                            RichText::new("Weighted sum searches are refused as \"too complex\" unless you are logged in. Enter your POESESSID above, or switch Match to \"At least N mods\".")
                                                .color(Color32::from_rgb(235, 150, 110)),
                                        );
                                    }
                                    let n_filters = stat_filter_count(item);
                                    let logged_in = !self.sess.trim().is_empty();
                                    ui.label(muted(format!("{n_filters} stat filters checked.")));
                                    if let Some((hc, n)) = self.complex_fail {
                                        if hc == logged_in && n_filters >= n {
                                            ui.label(
                                                RichText::new(format!(
                                                    "Searches with {n} or more filters were rejected as too complex{}.",
                                                    if logged_in { " even when logged in" } else { " without a POESESSID" }
                                                ))
                                                .color(Color32::from_rgb(235, 150, 110)),
                                            );
                                        }
                                    }
                                    ui.add_space(2.0);
                                    if !item.pseudos.is_empty() {
                                        ui.label(RichText::new("Pseudo totals (all mods combined)").strong().color(ACCENT));
                                        egui::Grid::new("pseudos").num_columns(4).spacing([12.0, 6.0]).show(ui, |ui| {
                                            for p in item.pseudos.iter_mut() {
                                                ui.add(egui::Checkbox::without_text(&mut p.enabled));
                                                if self.settings.mode == MatchMode::Weighted {
                                                    ui.add_enabled(
                                                        p.enabled,
                                                        egui::DragValue::new(&mut p.weight).speed(0.1).range(0.0..=10.0).prefix("weight "),
                                                    );
                                                } else {
                                                    ui.add_enabled(
                                                        p.enabled,
                                                        egui::DragValue::new(&mut p.min).speed(0.5).prefix("min "),
                                                    );
                                                }
                                                ui.label(muted(format!("has {}", fmt_num(p.total))));
                                                ui.add(egui::Label::new(&p.label).wrap_mode(egui::TextWrapMode::Wrap));
                                                ui.end_row();
                                            }
                                        });
                                        ui.add_space(6.0);
                                        ui.label(RichText::new("Individual mods").strong().color(ACCENT));
                                    }
                                    egui::Grid::new("mods").num_columns(4).spacing([12.0, 6.0]).show(ui, |ui| {
                                        for m in item.mods.iter_mut() {
                                            let matched = m.id.is_some();
                                            ui.add_enabled(matched, egui::Checkbox::without_text(&mut m.enabled));
                                            if self.settings.mode == MatchMode::Weighted {
                                                ui.add_enabled(
                                                    matched && m.enabled,
                                                    egui::DragValue::new(&mut m.weight).speed(0.1).range(0.0..=10.0).prefix("weight "),
                                                );
                                            } else {
                                                ui.add_enabled(
                                                    matched && m.enabled,
                                                    egui::DragValue::new(&mut m.min).speed(0.5).prefix("min "),
                                                );
                                            }
                                            let tag = if m.local { format!("{} · local", m.kind) } else { m.kind.clone() };
                                            ui.label(RichText::new(tag).small().color(kind_color(&m.kind)));
                                            let text = if !matched {
                                                RichText::new(format!("{}  (no stat match)", m.shown)).color(MUTED)
                                            } else if m.enabled {
                                                RichText::new(&m.shown)
                                            } else {
                                                RichText::new(&m.shown).color(Color32::from_rgb(160, 160, 170))
                                            };
                                            let r = ui.add(egui::Label::new(text).wrap_mode(egui::TextWrapMode::Wrap));
                                            if let Some(id) = &m.id {
                                                r.on_hover_text(format!("trade stat: {id}"));
                                            } else {
                                                r.on_hover_text(format!("No trade stat found for: {}", m.key));
                                            }
                                            ui.end_row();
                                        }
                                    });
                                }
                            };

                            if wide {
                                ui.horizontal_top(|ui| {
                                    let mut card_h = 0.0_f32;
                                    ui.vertical(|ui| {
                                        ui.set_width(left_w);
                                        card_h = item_tooltip(
                                            ui,
                                            item,
                                            self.tooltip_scale,
                                            if self.filters_h > 0.0 { Some(self.filters_h) } else { None },
                                        );
                                    });
                                    let right = ui.vertical(|ui| {
                                        ui.set_width(right_w);
                                        filters(ui, item);
                                    });
                                    // Fit the preview to the height of the filter list (see
                                    // `next_tooltip_scale`). Heights are measured after drawing, so
                                    // a new size applies from the next frame.
                                    let target = right.response.rect.height();
                                    self.filters_h = target;
                                    let next = next_tooltip_scale(
                                        self.tooltip_scale,
                                        card_h,
                                        target,
                                        &mut self.tooltip_overflow,
                                    );
                                    if next != self.tooltip_scale {
                                        self.tooltip_scale = next;
                                        ui.ctx().request_repaint();
                                    }
                                });
                            } else {
                                ui.vertical_centered(|ui| {
                                    ui.set_max_width(ui.available_width().min(380.0));
                                    item_tooltip(ui, item, 1.0, None);
                                });
                                ui.add_space(8.0);
                                filters(ui, item);
                            }
                        });
                    } else if !self.input.trim().is_empty() {
                        ui.label(
                            RichText::new("That doesn't look like a PoE2 item. Hover an item in game, press Ctrl+C, and paste it here.")
                                .color(Color32::from_rgb(235, 150, 110)),
                        );
                    }

                    // ── Action row: run the search and show its status ──
                    ui.horizontal_wrapped(|ui| {
                        let ready = self.item.is_some() && !self.busy;
                        let btn = egui::Button::new(
                            RichText::new("Price check").strong().color(Color32::from_rgb(22, 22, 26)),
                        )
                        .fill(ACCENT)
                        .min_size(egui::vec2(130.0, 32.0));
                        if ui.add_enabled(ready, btn).clicked() {
                            do_search = true;
                        }
                        ui.label(muted("Listings"));
                        ui.add(egui::DragValue::new(&mut self.settings.max_listings).range(10..=100).speed(1.0));
                        ui.checkbox(&mut self.settings.use_age_filter, "Ignore older than");
                        ui.add_enabled(
                            self.settings.use_age_filter,
                            egui::DragValue::new(&mut self.settings.max_age_days).range(1..=90).suffix(" days"),
                        );
                        if self.busy {
                            ui.spinner();
                        }
                        let bad = self.status.contains("Error") || self.status.contains("failed");
                        let c = if bad { Color32::from_rgb(235, 110, 110) } else { MUTED };
                        ui.label(RichText::new(&self.status).color(c));
                    });

                    // ── Results card: price summary and the listings table ──
                    if let Some(res) = &self.results {
                        card(ui, |ui| {
                            ui.label(RichText::new(&res.title).strong().size(16.0));
                            ui.horizontal_wrapped(|ui| {
                                if ui.button("Open on trade site").clicked() {
                                    open_url = true;
                                }
                                if ui.button("Copy link").clicked() {
                                    ui.ctx().copy_text(res.url.clone());
                                }
                            });
                            let (cur, per) = display_unit(res, &self.settings.show_in);
                            if let Some(sm) = &res.summary {
                                ui.add_space(2.0);
                                let pc = price_color(&format!("1 {cur}"));
                                ui.horizontal_wrapped(|ui| {
                                    let headline = summary_headline(res, &self.settings.show_in).unwrap_or_default();
                                    ui.label(RichText::new(headline).size(22.0).strong().color(pc));
                                    ui.label(muted(format!(
                                        "cheapest {} · median {} · highest {}",
                                        fmt_val(sm.min / per),
                                        fmt_val(sm.median / per),
                                        fmt_val(sm.max / per)
                                    )));
                                });
                                if let Some(r) = &res.rates {
                                    ui.horizontal_wrapped(|ui| {
                                        ui.label(muted("Show in"));
                                        egui::ComboBox::from_id_salt("show_in")
                                            .selected_text(if self.settings.show_in == "auto" { "auto".to_string() } else { self.settings.show_in.clone() })
                                            .show_ui(ui, |ui| {
                                                ui.selectable_value(&mut self.settings.show_in, "auto".to_string(), "auto");
                                                for c in ["divine", "exalted", "chaos", "regal", "mirror"] {
                                                    if r.values.contains_key(c) {
                                                        ui.selectable_value(&mut self.settings.show_in, c.to_string(), c);
                                                    }
                                                }
                                            });
                                    });
                                }
                                let how = if res.rates.is_some() {
                                    format!("converted to {cur} with poe.ninja rates")
                                } else {
                                    format!("priced in {cur}; exchange rates unavailable")
                                };
                                ui.label(muted(format!(
                                    "Based on {} of the cheapest {} listings (of {} total), {}.",
                                    sm.n,
                                    res.listings.len(),
                                    res.total,
                                    how
                                )));
                                if sm.dropped > 0 {
                                    ui.label(
                                        RichText::new(format!(
                                            "Ignored {} suspiciously cheap listing(s), shown struck through below.",
                                            sm.dropped
                                        ))
                                        .color(Color32::from_rgb(235, 150, 110)),
                                    );
                                }
                                if sm.all_stale {
                                    ui.label(
                                        RichText::new(format!(
                                            "Every loaded listing is older than {} days, so all of them were counted.",
                                            sm.max_age_days
                                        ))
                                        .color(Color32::from_rgb(235, 150, 110)),
                                    );
                                } else if sm.stale_dropped > 0 {
                                    ui.label(
                                        RichText::new(format!(
                                            "Ignored {} listing(s) older than {} days (dimmed below).",
                                            sm.stale_dropped, sm.max_age_days
                                        ))
                                        .color(Color32::from_rgb(235, 150, 110)),
                                    );
                                }
                                if !sm.unconverted.is_empty() {
                                    let o: Vec<String> =
                                        sm.unconverted.iter().map(|(c, n)| format!("{n} in {c}")).collect();
                                    let why = if res.rates.is_some() { "no exchange rate" } else { "other currencies" };
                                    ui.label(muted(format!("Not included ({why}): {}.", o.join(", "))));
                                }
                                ui.add_space(4.0);
                            }
                            if res.listings.is_empty() {
                                ui.label(muted("No listings found."));
                            } else {
                                egui::ScrollArea::both()
                                    .id_salt("results_scroll")
                                    .max_height(RESULTS_MAX_HEIGHT)
                                    .auto_shrink([false, true])
                                    .show(ui, |ui| {
                                        egui::Grid::new("results")
                                            .striped(true)
                                            .num_columns(6)
                                            .spacing([22.0, 7.0])
                                            .show(ui, |ui| {
                                                for h in ["Price", "≈", "Seller", "ilvl", "Listed", ""] {
                                                    ui.label(RichText::new(h).small().color(MUTED));
                                                }
                                                ui.end_row();
                                                let now = now_secs();
                                                for l in &res.listings {
                                                    let mut pt = RichText::new(&l.price).strong().color(price_color(&l.price));
                                                    if l.outlier {
                                                        pt = pt.strikethrough().color(MUTED);
                                                    } else if l.stale {
                                                        pt = pt.color(MUTED);
                                                    }
                                                    let r = ui.label(pt);
                                                    if l.outlier {
                                                        r.on_hover_text("Suspiciously cheap; ignored in the summary");
                                                    }
                                                    let approx = match (res.rates.is_some(), l.value) {
                                                        (true, Some(v)) => format!("{} {}", fmt_val(v / per), cur),
                                                        (true, None) => "—".to_string(),
                                                        (false, _) => String::new(),
                                                    };
                                                    ui.label(muted(approx));
                                                    ui.label(&l.seller);
                                                    ui.label(muted(l.ilvl.clone()));
                                                    // Age of the listing: green when under a day old, amber from a
                                                    // week up, dim when past the user's limit.
                                                    let age = match l.listed_at {
                                                        Some(t) => ago(t),
                                                        None => l.listed.clone(),
                                                    };
                                                    let age_color = match l.listed_at {
                                                        _ if l.stale => MUTED,
                                                        Some(t) if now.saturating_sub(t) < 86_400 => Color32::from_rgb(120, 200, 140),
                                                        Some(t) if now.saturating_sub(t) >= 7 * 86_400 => Color32::from_rgb(230, 170, 90),
                                                        _ => MUTED,
                                                    };
                                                    let age_label = ui.label(RichText::new(age).color(age_color));
                                                    age_label.on_hover_text(if l.stale {
                                                        format!("Listed {} (UTC). Older than your limit, so ignored in the summary.", l.listed)
                                                    } else {
                                                        format!("Listed {} (UTC)", l.listed)
                                                    });
                                                    match &l.whisper {
                                                        Some(w) => {
                                                            if ui
                                                                .add(egui::Button::new(RichText::new("Copy whisper").small()))
                                                                .clicked()
                                                            {
                                                                ui.ctx().copy_text(w.clone());
                                                            }
                                                        }
                                                        None => {
                                                            ui.label(muted("—"));
                                                        }
                                                    }
                                                    ui.end_row();
                                                }
                                            });
                                    });
                            }
                        });
                    }

                    // ── History card: recent checks, collapsed by default ──
                    if !self.history.is_empty() {
                        card(ui, |ui| {
                            egui::CollapsingHeader::new(
                                RichText::new(format!("History ({})", self.history.len())).strong().color(ACCENT),
                            )
                            .id_salt("history")
                            .default_open(false)
                            .show(ui, |ui| {
                                egui::Grid::new("history_grid").num_columns(4).spacing([14.0, 7.0]).show(ui, |ui| {
                                    for (i, h) in self.history.iter().enumerate() {
                                        ui.label(RichText::new(&h.title).color(rarity_color(&h.rarity)));
                                        ui.label(RichText::new(&h.price).strong());
                                        ui.label(muted(format!("{} · {}", h.league, ago(h.when))));
                                        ui.horizontal(|ui| {
                                            if ui.small_button("Load").clicked() {
                                                history_action = Some((i, false));
                                            }
                                            if ui.small_button("Check again").clicked() {
                                                history_action = Some((i, true));
                                            }
                                        });
                                        ui.end_row();
                                    }
                                });
                                if ui.small_button("Clear history").clicked() {
                                    clear_history = true;
                                }
                            });
                        });
                    }
                });
            });

        phase("actions");
        if do_clear {
            self.input.clear();
            self.reparse();
        }
        if open_url {
            if let Some(url) = self.results.as_ref().map(|r| r.url.clone()) {
                let opened = std::process::Command::new("xdg-open")
                    .arg(&url)
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn()
                    .is_ok();
                if !opened {
                    ctx.copy_text(url);
                    self.status = "Couldn't launch a browser (is xdg-open installed?); link copied instead".into();
                }
            }
        }
        if do_clip {
            self.read_clipboard(true);
        }
        if do_reparse {
            self.reparse();
        }
        if do_pct {
            self.apply_pct();
        }
        if clear_history {
            self.history.clear();
            save_history(&self.history);
        }
        // History entries are loaded into the current league, not the one they were checked in,
        // so the exchange rates already loaded stay valid for the new search.
        if let Some((i, check_now)) = history_action {
            if let Some(h) = self.history.get(i).cloned() {
                self.input = h.text;
                self.reparse();
                self.status = format!("Loaded {}", h.title);
                if check_now {
                    do_search = true;
                }
            }
        }
        if do_search {
            self.start_search();
        }
        phase_end();
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([780.0, 860.0])
            .with_min_inner_size([560.0, 480.0]),

        // Vsync is a saved preference (see the settings page); it can only change at start-up.
        glow_options: eframe::egui_glow::GlowConfiguration {
            vsync: load_settings().vsync,
            ..Default::default()
        },
        ..Default::default()
    };
    spawn_watchdog();
    eframe::run_native(
        APP_NAME,
        options,
        Box::new(|cc| {
            apply_theme(&cc.egui_ctx);
            Ok(Box::new(App::new(cc)))
        }),
    )
}

// Unit tests live in `src/tests.rs` and are only built by `cargo test`.
#[cfg(test)]
mod tests;