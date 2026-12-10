//! Unit tests. Run them with `cargo test`.
//!
//! They use no network and no files: item text is pasted in as strings and the trade site's stat
//! list is replaced by a tiny fake one (`test_db`). The three sample items below are copied from
//! items checked while building the app, so they exercise the cases that caused real bugs:
//! an "(augmented)" property that looked like a mod, armour mods that must match the *local* stat,
//! a rune line that needs the "rune" tag, and unique items whose mods start unchecked.

use super::*;
use reqwest::header::{HeaderMap, HeaderValue};
use reqwest::StatusCode;
use serde_json::json;
use std::collections::HashMap;
use std::time::Duration;

// ───────────────────────── Sample items ─────────────────────────

/// A rare body armour. The "(augmented)" property must not be read as a mod.
const RARE_ARMOUR: &str = "Item Class: Body Armours
Rarity: Rare
Dragon Coat
Quilted Vest
--------
Evasion Rating: 95 (augmented)
--------
Requires: Level 6, 10 Dex
--------
Item Level: 9
--------
+18 to maximum Life
+46 to Evasion Rating
+6% to Lightning Resistance
+6 to Dexterity
+10% to Fire Resistance";

/// A rare spear with a socketed rune, plus several lines that are not mods.
const RARE_SPEAR: &str = "Item Class: Spears
Rarity: Rare
Hate Edge
Forked Spear
--------
Quality: +8% (augmented)
Physical Damage: 30-91 (augmented)
Lightning Damage: 1-10 (lightning)
Critical Hit Chance: 6.17%
Attacks per Second: 1.55
--------
Requires: Level 26, 17 Str, 38 Dex
--------
Sockets: S
--------
Item Level: 29
--------
Adds 1 to 10 Lightning Damage (rune)
--------
Grants Skill: Spear Throw
--------
82% increased Physical Damage
Adds 1 to 5 Physical Damage
15% increased Physical Damage
+16 to Accuracy Rating
Grants 3 Life per Enemy Hit
+11% to Critical Damage Bonus
+1.17% to Critical Hit Chance";

/// A unique helmet: a fixed effect with no number and two lines of flavour text.
const UNIQUE_HELM: &str = "Item Class: Helmets
Rarity: Unique
The Smiling Knight
Cowled Helm
--------
Armour: 200 (augmented)
Evasion Rating: 175 (augmented)
--------
Requires: Level 26, 22 Str, 22 Dex
--------
Item Level: 38
--------
150% increased Armour and Evasion
+61 to Accuracy Rating
25% increased Critical Hit Chance
Aggravate Bleeding on targets you Critically Hit with Attacks
--------
He never spoke a word. His opponents imagined
their own personal mockeries, most cruel.";

/// Made up (not copied from the game): a corrupted ring with quality.
const CORRUPTED_RING: &str = "Item Class: Rings
Rarity: Rare
Doom Loop
Sapphire Ring
--------
Quality: +20% (augmented)
--------
Item Level: 82
--------
+30 to maximum Life
--------
Corrupted";

/// Made up: a magic item, whose name line holds the affixes, with a class the app has no
/// category for.
const MAGIC_JEWEL: &str = "Item Class: Jewels
Rarity: Magic
Sapphire Jewel of Wealth
--------
Item Level: 10";

// ───────────────────────── Fake trade stat list ─────────────────────────

/// Builds a stat list from (text, group, id, is_local) entries, keyed the same way the real one is.
fn db(entries: &[(&str, &str, &str, bool)]) -> StatsDb {
    let mut db: StatsDb = HashMap::new();
    for (text, group, id, local) in entries {
        db.entry(canon(text)).or_default().push((group.to_string(), id.to_string(), *local));
    }
    db
}

/// A small stat list covering the sample items: global and local variants where the real list
/// has both, a rune stat, and pseudo stats.
fn test_db() -> StatsDb {
    db(&[
        ("+# to maximum Life", "explicit", "explicit.life", false),
        ("+# to Evasion Rating", "explicit", "explicit.evasion_global", false),
        ("+# to Evasion Rating (Local)", "explicit", "explicit.evasion_local", true),
        ("+#% to Lightning Resistance", "explicit", "explicit.lightning_res", false),
        ("+# to Dexterity", "explicit", "explicit.dex", false),
        ("+#% to Fire Resistance", "explicit", "explicit.fire_res", false),
        ("#% increased Physical Damage", "explicit", "explicit.phys_inc_global", false),
        ("#% increased Physical Damage (Local)", "explicit", "explicit.phys_inc_local", true),
        ("Adds # to # Physical Damage", "explicit", "explicit.phys_add_global", false),
        ("Adds # to # Physical Damage (Local)", "explicit", "explicit.phys_add_local", true),
        ("+# to Accuracy Rating", "explicit", "explicit.acc_global", false),
        ("+# to Accuracy Rating (Local)", "explicit", "explicit.acc_local", true),
        ("Adds # to # Lightning Damage", "rune", "rune.lightning_add", false),
        ("#% increased Armour and Evasion", "explicit", "explicit.armour_evasion_global", false),
        ("#% increased Armour and Evasion (Local)", "explicit", "explicit.armour_evasion_local", true),
        ("+# total maximum Life", "pseudo", "pseudo.life", false),
        ("+#% total Elemental Resistance", "pseudo", "pseudo.ele_res", false),
        ("+#% total Fire Resistance", "pseudo", "pseudo.fire_res", false),
        ("+# total to Dexterity", "pseudo", "pseudo.dex", false),
    ])
}

fn item(text: &str) -> Item {
    parse_item(text, Some(&test_db())).expect("the sample should parse as an item")
}

fn mod_with<'a>(it: &'a Item, shown: &str) -> &'a ModLine {
    it.mods.iter().find(|m| m.shown == shown).unwrap_or_else(|| panic!("no mod shown as {shown:?}"))
}

// ───────────────────────── Text cleanup ─────────────────────────

#[test]
fn canon_removes_plus_markup_local_label_and_case() {
    assert_eq!(canon("+# to [Evasion|Evasion Rating] (Local)"), "# to evasion rating");
    assert_eq!(canon("  +#%   increased   Damage "), "#% increased damage");
    assert_eq!(canon("#% to [Fire] Resistance"), "#% to fire resistance");
}

#[test]
fn normalize_reads_a_rune_line() {
    let p = normalize("+32(25-35) to maximum Life (rune)");
    assert_eq!(p.kind, "rune");
    assert_eq!(p.lookup, "+# to maximum Life");
    assert_eq!(p.shown, "+32 to maximum Life");
    assert_eq!(p.values, vec![32.0]);
    assert!(!p.augmented);
}

#[test]
fn normalize_flags_augmented_without_changing_kind() {
    let p = normalize("Evasion Rating: 95 (augmented)");
    assert_eq!(p.kind, "explicit");
    assert!(p.augmented);
    assert_eq!(p.shown, "Evasion Rating: 95");
}

#[test]
fn normalize_reads_several_and_decimal_numbers() {
    let p = normalize("Adds 5 to 10 Fire Damage");
    assert_eq!(p.lookup, "Adds # to # Fire Damage");
    assert_eq!(p.values, vec![5.0, 10.0]);
    let q = normalize("+1.17% to Critical Hit Chance");
    assert_eq!(q.lookup, "+#% to Critical Hit Chance");
    assert_eq!(q.values, vec![1.17]);
}

#[test]
fn normalize_recognises_every_tag() {
    for tag in ["implicit", "rune", "enchant", "crafted", "fractured", "desecrated"] {
        assert_eq!(normalize(&format!("+5 to Strength ({tag})")).kind, tag);
    }
    assert_eq!(normalize("+5 to Strength").kind, "explicit");
}

#[test]
fn is_item_text_requires_the_item_class_line() {
    assert!(is_item_text("Item Class: Rings\nRarity: Rare"));
    assert!(is_item_text("\n  Item Class: Rings"));
    assert!(!is_item_text("fn main() { // Rarity: Rare }"));
    assert!(!is_item_text(""));
}

// ───────────────────────── Stat matching ─────────────────────────

#[test]
fn parse_stats_keys_by_canonical_text_and_flags_local() {
    let v = json!({"result": [
        {"id": "explicit", "entries": [
            {"id": "explicit.stat_1", "text": "+# to Evasion Rating (Local)"},
            {"id": "explicit.stat_2", "text": "+# to [Evasion|Evasion Rating]"}
        ]},
        {"id": "pseudo", "entries": [{"id": "pseudo.p1", "text": "+# total maximum Life"}]}
    ]});
    let db = parse_stats(&v);
    let e = &db["# to evasion rating"];
    assert_eq!(e.len(), 2);
    assert!(e[0].2, "the (Local) text should be flagged local");
    assert!(!e[1].2);
    assert_eq!(db["# total maximum life"][0].0, "pseudo");
}

#[test]
fn find_stat_prefers_the_requested_variant() {
    let db = test_db();
    let key = "# to evasion rating";
    assert_eq!(find_stat(&db, "explicit", key, true), Some(("explicit.evasion_local".to_string(), true)));
    assert_eq!(find_stat(&db, "explicit", key, false), Some(("explicit.evasion_global".to_string(), false)));
}

#[test]
fn find_stat_falls_back_between_groups_and_variants() {
    let db = test_db();
    // Only a global rune stat exists, so asking for the local one still finds it.
    assert_eq!(
        find_stat(&db, "rune", "adds # to # lightning damage", true),
        Some(("rune.lightning_add".to_string(), false))
    );
    // A rune-tagged line with no rune stat falls back to the explicit group.
    assert_eq!(
        find_stat(&db, "rune", "# to dexterity", false),
        Some(("explicit.dex".to_string(), false))
    );
    assert_eq!(find_stat(&db, "explicit", "# to nothing at all", false), None);
}

#[test]
fn find_pseudo_respects_required_and_excluded_words() {
    let db = test_db();
    let ele = find_pseudo(&db, &["total", "elemental", "resistance"], &["fire", "cold", "lightning", "chaos"]);
    assert_eq!(ele.as_deref(), Some("pseudo.ele_res"));
    let life = find_pseudo(&db, &["total", "maximum life"], &["%", "regen", "leech"]);
    assert_eq!(life.as_deref(), Some("pseudo.life"));
    assert_eq!(find_pseudo(&db, &["total", "maximum mana"], &["%"]), None);
}

#[test]
fn plural_and_singular_wording_still_match() {
    // The game prints "Has 2 Charm Slots"; the trade site lists "Has # Charm Slot".
    let singular = db(&[("Has # Charm Slot", "explicit", "explicit.charm_slots", false)]);
    let key = canon("Has # Charm Slots");
    assert_eq!(find_stat(&singular, "explicit", &key, false), Some(("explicit.charm_slots".to_string(), false)));
    // ...and the other way round, and with the "(s)" spelling.
    let plural = db(&[("Has # Charm Slots", "explicit", "explicit.charm_slots", false)]);
    assert!(find_stat(&plural, "explicit", &canon("Has # Charm Slot"), false).is_some());
    let bracketed = db(&[("Has # Charm Slot(s)", "explicit", "explicit.charm_slots", false)]);
    assert!(find_stat(&bracketed, "explicit", &canon("Has # Charm Slots"), false).is_some());
}

#[test]
fn unrelated_stats_are_not_matched_by_the_plural_fallback() {
    let stats = db(&[("Has # Charm Slot", "explicit", "explicit.charm_slots", false)]);
    assert_eq!(find_stat(&stats, "explicit", &canon("Has # Flask Slots"), false), None);
    assert_eq!(find_stat(&stats, "explicit", &canon("# Charm Slots"), false), None);
}

#[test]
fn an_exact_match_wins_over_a_plural_one() {
    let stats = db(&[
        ("Has # Charm Slots", "explicit", "explicit.exact", false),
        ("Has # Charm Slot", "explicit", "explicit.singular", false),
    ]);
    assert_eq!(
        find_stat(&stats, "explicit", &canon("Has # Charm Slots"), false),
        Some(("explicit.exact".to_string(), false))
    );
}

#[test]
fn loose_ignores_plural_endings_only() {
    assert_eq!(loose("has # charm slots"), "has # charm slot");
    assert_eq!(loose("# charm slot(s)"), "# charm slot");
    assert_eq!(loose("# to all attributes"), "# to all attribute");
    assert_eq!(loose("# to glass"), "# to glass"); // "ss" is not a plural
    assert_eq!(loose("has # slot"), "has # slot"); // short words like "has" are left alone
}

#[test]
fn a_belt_line_with_a_plural_charm_count_is_matched_end_to_end() {
    let stats = db(&[("Has # Charm Slot", "implicit", "implicit.charm_slots", false)]);
    let text = "Item Class: Belts\nRarity: Rare\nLoath Locket\nRawhide Belt\n--------\nItem Level: 38\n--------\nHas 2 Charm Slots";
    let it = parse_item(text, Some(&stats)).unwrap();
    let slots = mod_with(&it, "Has 2 Charm Slots");
    assert_eq!(slots.id.as_deref(), Some("implicit.charm_slots"));
}

#[test]
fn number_variants_keep_some_numbers_fixed() {
    let v = number_variants("Every 5 Rage also grants 5% of Damage taken Recouped as Life");
    assert_eq!(v.len(), 3);
    // Fewest fixed numbers first, in position order.
    assert_eq!(v[0].0, "Every 5 Rage also grants #% of Damage taken Recouped as Life");
    assert_eq!(v[0].1, vec![5.0]);
    assert_eq!(v[1].0, "Every # Rage also grants 5% of Damage taken Recouped as Life");
    assert_eq!(v[1].1, vec![5.0]);
    assert_eq!(v[2].0, "Every 5 Rage also grants 5% of Damage taken Recouped as Life");
    assert!(v[2].1.is_empty());
}

#[test]
fn number_variants_ignore_lines_with_no_or_too_many_numbers() {
    assert!(number_variants("Grants Skill Fireball").is_empty());
    assert!(number_variants("1 2 3 4 5").is_empty());
    assert_eq!(number_variants("+30 to maximum Life").len(), 1);
}

#[test]
fn a_stat_with_a_fixed_number_in_its_wording_is_matched() {
    let stats = db(&[(
        "Every 5 Rage also grants #% of Damage taken Recouped as Life",
        "explicit",
        "explicit.rage_recoup",
        false,
    )]);
    let text = "Item Class: Talismans\nRarity: Rare\nA Talisman\nNettle Talisman\n--------\nItem Level: 44\n--------\nEvery 5 Rage also grants 7% of Damage taken Recouped as Life";
    let it = parse_item(text, Some(&stats)).unwrap();
    let m = mod_with(&it, "Every 5 Rage also grants 7% of Damage taken Recouped as Life");
    assert_eq!(m.id.as_deref(), Some("explicit.rage_recoup"));
    // Only the 7 varies from item to item, so the 5 must not be part of the roll.
    assert_eq!(m.avg, 7.0);
}

#[test]
fn an_all_variable_stat_text_is_preferred_over_one_with_fixed_numbers() {
    let stats = db(&[
        ("Every # Rage also grants #% of Damage taken Recouped as Life", "explicit", "explicit.all_variable", false),
        ("Every 5 Rage also grants #% of Damage taken Recouped as Life", "explicit", "explicit.fixed_five", false),
    ]);
    let text = "Item Class: Talismans\nRarity: Rare\nA Talisman\nNettle Talisman\n--------\nItem Level: 44\n--------\nEvery 5 Rage also grants 7% of Damage taken Recouped as Life";
    let it = parse_item(text, Some(&stats)).unwrap();
    let m = it.mods.iter().find(|m| m.shown.starts_with("Every 5 Rage")).unwrap();
    assert_eq!(m.id.as_deref(), Some("explicit.all_variable"));
    assert_eq!(m.avg, 6.0); // both numbers vary here: (5 + 7) / 2
}

#[test]
fn talismans_are_weapons_and_bucklers_are_armour() {
    assert_eq!(category_for("Talismans"), Some("weapon.talisman"));
    assert_eq!(category_for("Bucklers"), Some("armour.buckler"));
    let text = "Item Class: Talismans\nRarity: Rare\nA Talisman\nNettle Talisman\n--------\nItem Level: 44\n--------\n90% increased Physical Damage";
    let it = parse_item(text, Some(&test_db())).unwrap();
    let m = mod_with(&it, "90% increased Physical Damage");
    assert_eq!(m.id.as_deref(), Some("explicit.phys_inc_local"));
    assert!(m.local);
}


// ───────────────────────── Item parsing ─────────────────────────

#[test]
fn rare_armour_header_and_properties() {
    let it = item(RARE_ARMOUR);
    assert_eq!(it.rarity, "Rare");
    assert_eq!(it.class, "Body Armours");
    assert_eq!(it.name.as_deref(), Some("Dragon Coat"));
    assert_eq!(it.base, "Quilted Vest");
    assert_eq!(it.ilvl, Some(9));
    assert_eq!(it.quality, None);
    assert!(!it.corrupted);
}

#[test]
fn augmented_property_and_requirements_are_not_mods() {
    let it = item(RARE_ARMOUR);
    assert_eq!(it.mods.len(), 5);
    assert!(it.mods.iter().all(|m| !m.shown.starts_with("Evasion Rating:")));
    assert!(it.mods.iter().all(|m| !m.shown.starts_with("Requires")));
    assert!(it.mods.iter().all(|m| !m.shown.starts_with("Item Level")));
}

#[test]
fn armour_defence_mod_matches_the_local_stat_and_others_the_global_one() {
    let it = item(RARE_ARMOUR);
    let evasion = mod_with(&it, "+46 to Evasion Rating");
    assert_eq!(evasion.id.as_deref(), Some("explicit.evasion_local"));
    assert!(evasion.local);
    let life = mod_with(&it, "+18 to maximum Life");
    assert_eq!(life.id.as_deref(), Some("explicit.life"));
    assert!(!life.local);
    // Dexterity is not a defence stat, so armour still uses the global variant.
    assert_eq!(mod_with(&it, "+6 to Dexterity").id.as_deref(), Some("explicit.dex"));
}

#[test]
fn rare_mods_start_checked_with_their_rolled_values() {
    let it = item(RARE_ARMOUR);
    assert!(it.mods.iter().all(|m| m.enabled && m.kind == "explicit" && m.id.is_some()));
    assert_eq!(mod_with(&it, "+18 to maximum Life").avg, 18.0);
    assert_eq!(mod_with(&it, "+10% to Fire Resistance").avg, 10.0);
    assert!(it.mods.iter().all(|m| m.weight == 1.0 && m.min == 0.0));
}

#[test]
fn pseudo_totals_add_related_mods_together() {
    let it = item(RARE_ARMOUR);
    let labels: Vec<&str> = it.pseudos.iter().map(|p| p.label.as_str()).collect();
    assert_eq!(labels, vec!["Total Elemental Resistance", "Total maximum Life", "Total to Dexterity"]);
    let total = |label: &str| it.pseudos.iter().find(|p| p.label == label).unwrap().total;
    assert_eq!(total("Total Elemental Resistance"), 16.0); // 6% lightning + 10% fire
    assert_eq!(total("Total maximum Life"), 18.0);
    assert_eq!(total("Total to Dexterity"), 6.0);
    assert!(it.pseudos.iter().all(|p| !p.enabled));
}

#[test]
fn all_elemental_resistances_counts_three_times() {
    let text = "Item Class: Rings\nRarity: Rare\nA Ring\nSapphire Ring\n--------\nItem Level: 5\n--------\n+10% to all Elemental Resistances";
    let it = parse_item(text, Some(&test_db())).unwrap();
    let ele = it.pseudos.iter().find(|p| p.label == "Total Elemental Resistance").unwrap();
    assert_eq!(ele.total, 30.0);
}

#[test]
fn without_a_stat_list_the_item_parses_but_has_no_mods() {
    let it = parse_item(RARE_ARMOUR, None).unwrap();
    assert_eq!(it.base, "Quilted Vest");
    assert!(it.mods.is_empty());
    assert!(it.pseudos.is_empty());
}

#[test]
fn text_that_is_not_an_item_is_rejected() {
    assert!(parse_item("hello world", None).is_none());
    assert!(parse_item("", Some(&test_db())).is_none());
    assert!(parse_item("Item Class: Rings", Some(&test_db())).is_none()); // no rarity line
}

#[test]
fn weapon_mods_prefer_local_stats() {
    let it = item(RARE_SPEAR);
    assert_eq!(it.ilvl, Some(29));
    assert_eq!(it.quality, Some(8));
    for shown in ["82% increased Physical Damage", "15% increased Physical Damage"] {
        let m = mod_with(&it, shown);
        assert_eq!(m.id.as_deref(), Some("explicit.phys_inc_local"));
        assert!(m.local);
    }
    assert_eq!(mod_with(&it, "Adds 1 to 5 Physical Damage").id.as_deref(), Some("explicit.phys_add_local"));
    assert_eq!(mod_with(&it, "+16 to Accuracy Rating").id.as_deref(), Some("explicit.acc_local"));
}

#[test]
fn rune_line_gets_the_rune_kind_and_starts_unchecked() {
    let it = item(RARE_SPEAR);
    let rune = mod_with(&it, "Adds 1 to 10 Lightning Damage");
    assert_eq!(rune.kind, "rune");
    assert_eq!(rune.id.as_deref(), Some("rune.lightning_add"));
    assert!(!rune.enabled, "runes are never checked automatically");
}

#[test]
fn spear_property_lines_are_not_mods_but_unmatched_numbered_lines_are_listed() {
    let it = item(RARE_SPEAR);
    // 1 rune + 7 mod lines; "Grants Skill", "Sockets", "Requires" and the property lines are left out.
    assert_eq!(it.mods.len(), 8);
    assert_eq!(it.mods.iter().filter(|m| m.id.is_some()).count(), 5);
    let grants = mod_with(&it, "Grants 3 Life per Enemy Hit");
    assert!(grants.id.is_none());
    assert!(!grants.enabled);
    assert!(it.mods.iter().all(|m| !m.shown.contains("Spear Throw")));
}

#[test]
fn unique_items_start_with_every_mod_unchecked() {
    let it = item(UNIQUE_HELM);
    assert_eq!(it.rarity, "Unique");
    assert_eq!(it.name.as_deref(), Some("The Smiling Knight"));
    assert_eq!(it.base, "Cowled Helm");
    assert_eq!(it.mods.len(), 3);
    assert!(it.mods.iter().all(|m| !m.enabled));
    // Matching still works; only the default checkbox state differs.
    assert_eq!(
        mod_with(&it, "150% increased Armour and Evasion").id.as_deref(),
        Some("explicit.armour_evasion_local")
    );
    assert_eq!(mod_with(&it, "+61 to Accuracy Rating").id.as_deref(), Some("explicit.acc_global"));
}

#[test]
fn flavour_text_and_numberless_effects_are_not_mods() {
    let it = item(UNIQUE_HELM);
    assert!(it.mods.iter().all(|m| !m.shown.contains("mockeries")));
    assert!(it.mods.iter().all(|m| !m.shown.contains("Aggravate Bleeding")));
}

#[test]
fn quality_corruption_and_item_level_are_read() {
    let it = item(CORRUPTED_RING);
    assert_eq!(it.ilvl, Some(82));
    assert_eq!(it.quality, Some(20));
    assert!(it.corrupted);
    assert_eq!(it.mods.len(), 1);
    assert!(!it.mods[0].local, "rings are neither weapons nor armour");
}

#[test]
fn magic_items_have_no_separate_name() {
    let it = item(MAGIC_JEWEL);
    assert_eq!(it.rarity, "Magic");
    assert_eq!(it.name, None);
    assert_eq!(it.base, "Sapphire Jewel of Wealth");
}

#[test]
fn item_classes_map_to_trade_categories() {
    assert_eq!(category_for("Body Armours"), Some("armour.chest"));
    assert_eq!(category_for("Rings"), Some("accessory.ring"));
    assert_eq!(category_for("Spears"), Some("weapon.spear"));
    assert_eq!(category_for("Jewels"), None);
}

// ───────────────────────── Search building ─────────────────────────

fn opts(mode: MatchMode) -> Opts {
    Opts {
        max_listings: 20,
        league: "Test".into(),
        sess: String::new(),
        match_base: false,
        use_ilvl: false,
        ilvl_min: 0,
        use_quality: false,
        quality_min: 0,
        corrupted: Tri::Any,
        mode,
        count_min: 3,
        score_pct: 85.0,
        max_age_secs: None,
        outlier_frac: 0.4,
    }
}

#[test]
fn all_mode_requires_every_checked_mod() {
    let it = item(RARE_ARMOUR);
    let q = build_query(&it, &opts(MatchMode::All)).unwrap();
    let stats = &q["query"]["stats"];
    assert_eq!(stats.as_array().unwrap().len(), 1);
    assert_eq!(stats[0]["type"], "and");
    assert_eq!(stats[0]["filters"].as_array().unwrap().len(), 5);
    assert!(q.get("engine").is_none());
    assert_eq!(q["sort"]["price"], "asc");
}

#[test]
fn rares_are_searched_by_category_unless_the_base_is_matched() {
    let it = item(RARE_ARMOUR);
    let by_category = build_query(&it, &opts(MatchMode::All)).unwrap();
    let tf = &by_category["query"]["filters"]["type_filters"]["filters"];
    assert_eq!(tf["category"]["option"], "armour.chest");
    assert_eq!(tf["rarity"]["option"], "nonunique");
    assert!(by_category["query"].get("type").is_none());

    let mut o = opts(MatchMode::All);
    o.match_base = true;
    let by_base = build_query(&it, &o).unwrap();
    assert_eq!(by_base["query"]["type"], "Quilted Vest");
}

#[test]
fn minimums_only_appear_when_above_zero() {
    let mut it = item(RARE_ARMOUR);
    it.mods[0].min = 15.0;
    let q = build_query(&it, &opts(MatchMode::All)).unwrap();
    let filters = q["query"]["stats"][0]["filters"].as_array().unwrap();
    assert_eq!(filters[0]["value"]["min"].as_f64(), Some(15.0));
    assert!(filters[1].get("value").is_none());
}

#[test]
fn pseudo_totals_come_first_and_stay_required() {
    let mut it = item(RARE_ARMOUR);
    it.pseudos[0].enabled = true;
    it.pseudos[0].min = 15.0;
    let q = build_query(&it, &opts(MatchMode::All)).unwrap();
    let filters = q["query"]["stats"][0]["filters"].as_array().unwrap();
    assert_eq!(filters.len(), 6);
    assert_eq!(filters[0]["id"], "pseudo.ele_res");
    assert_eq!(filters[0]["value"]["min"].as_f64(), Some(15.0));
}

#[test]
fn at_least_mode_sends_a_count_group() {
    let it = item(RARE_ARMOUR);
    let q = build_query(&it, &opts(MatchMode::AtLeast)).unwrap();
    let stats = &q["query"]["stats"];
    assert_eq!(stats[1]["type"], "count");
    assert_eq!(stats[1]["value"]["min"], 3);
    assert_eq!(stats[1]["filters"].as_array().unwrap().len(), 5);
}

#[test]
fn at_least_count_is_capped_at_the_number_of_checked_mods() {
    let it = item(RARE_ARMOUR);
    let mut o = opts(MatchMode::AtLeast);
    o.count_min = 9;
    let q = build_query(&it, &o).unwrap();
    assert_eq!(q["query"]["stats"][1]["value"]["min"], 5);
}

#[test]
fn at_least_with_a_single_mod_falls_back_to_all() {
    let mut it = item(RARE_ARMOUR);
    for m in it.mods.iter_mut().skip(1) {
        m.enabled = false;
    }
    let q = build_query(&it, &opts(MatchMode::AtLeast)).unwrap();
    assert_eq!(q["query"]["stats"].as_array().unwrap().len(), 1);
    assert_eq!(q["query"]["stats"][0]["type"], "and");
}

#[test]
fn weighted_mode_scales_each_weight_by_the_items_own_roll() {
    let it = item(RARE_ARMOUR);
    let q = build_query(&it, &opts(MatchMode::Weighted)).unwrap();
    assert_eq!(q["engine"], "new");
    let group = &q["query"]["stats"][1];
    assert_eq!(group["type"], "weight");
    // Five mods of weight 1 give this item a score of 5; 85% of that, less a hair, is 4.24.
    assert!((group["value"]["min"].as_f64().unwrap() - 4.24).abs() < 1e-9);
    let weight_of = |id: &str| {
        group["filters"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["id"] == id)
            .unwrap()["value"]["weight"]
            .as_f64()
            .unwrap()
    };
    assert!((weight_of("explicit.life") - 1.0 / 18.0).abs() < 1e-6);
    assert!((weight_of("explicit.evasion_local") - 1.0 / 46.0).abs() < 1e-6);
    assert!((weight_of("explicit.fire_res") - 0.1).abs() < 1e-9);
}

#[test]
fn weighted_importance_changes_the_weight_and_the_target() {
    let mut it = item(RARE_ARMOUR);
    it.mods[0].weight = 2.0; // life counts double
    assert_eq!(total_importance(&it), 6.0);
    let g = weighted_group(&it, 100.0).unwrap();
    let life = g["filters"].as_array().unwrap().iter().find(|f| f["id"] == "explicit.life").unwrap();
    assert!((life["value"]["weight"].as_f64().unwrap() - 2.0 / 18.0).abs() < 1e-6);
}

#[test]
fn weighted_mode_with_nothing_checked_sends_a_plain_search() {
    let mut it = item(RARE_ARMOUR);
    for m in it.mods.iter_mut() {
        m.enabled = false;
    }
    assert!(weighted_group(&it, 85.0).is_none());
    let q = build_query(&it, &opts(MatchMode::Weighted)).unwrap();
    assert!(q.get("engine").is_none());
    assert_eq!(q["query"]["stats"].as_array().unwrap().len(), 1);
}

#[test]
fn counting_checked_filters_and_total_importance() {
    let mut it = item(RARE_ARMOUR);
    assert_eq!(checked_mod_count(&it), 5);
    assert_eq!(stat_filter_count(&it), 5);
    it.pseudos[0].enabled = true;
    assert_eq!(stat_filter_count(&it), 6);
    it.mods[0].enabled = false;
    assert_eq!(checked_mod_count(&it), 4);
    for m in it.mods.iter_mut() {
        m.enabled = false;
    }
    it.pseudos[0].enabled = false;
    let none = total_importance(&it);
    assert_eq!(none, 0.0);
    assert!(!none.is_sign_negative(), "an empty total must not print as -0.0");
}

#[test]
fn unique_searches_use_the_name_and_base() {
    let it = item(UNIQUE_HELM);
    let mut o = opts(MatchMode::All);
    o.match_base = true;
    let q = build_query(&it, &o).unwrap();
    assert_eq!(q["query"]["name"], "The Smiling Knight");
    assert_eq!(q["query"]["type"], "Cowled Helm");
    assert!(q["query"]["filters"].get("type_filters").is_none());
}

#[test]
fn item_filters_are_sent_when_chosen() {
    let it = item(RARE_ARMOUR);
    let mut o = opts(MatchMode::All);
    o.use_ilvl = true;
    o.ilvl_min = 80;
    o.use_quality = true;
    o.quality_min = 15;
    o.corrupted = Tri::No;
    let q = build_query(&it, &o).unwrap();
    let misc = &q["query"]["filters"]["misc_filters"]["filters"];
    assert_eq!(misc["ilvl"]["min"], 80);
    assert_eq!(misc["quality"]["min"], 15);
    assert_eq!(misc["corrupted"]["option"], "false");
}

#[test]
fn magic_items_without_a_known_category_cannot_be_searched() {
    let it = item(MAGIC_JEWEL);
    assert!(build_query(&it, &opts(MatchMode::All)).is_err());
}

#[test]
fn stat_filter_adds_a_minimum_only_when_positive() {
    assert!(stat_filter("x", 0.0).get("value").is_none());
    assert_eq!(stat_filter("x", 3.5)["value"]["min"].as_f64(), Some(3.5));
    assert_eq!(stat_filter("x", 1.0)["id"], "x");
}

// ───────────────────────── Price summary ─────────────────────────

fn listing(amount: f64, currency: &str, age_secs: Option<u64>) -> Listing {
    Listing {
        amount,
        currency: currency.to_string(),
        value: None,
        outlier: false,
        price: format!("{amount} {currency}"),
        seller: "seller".into(),
        ilvl: String::new(),
        listed: String::new(),
        listed_at: age_secs.map(|a| now_secs().saturating_sub(a)),
        stale: false,
        whisper: None,
    }
}

fn listings(amounts: &[f64], currency: &str) -> Vec<Listing> {
    amounts.iter().map(|a| listing(*a, currency, None)).collect()
}

fn rates() -> Rates {
    let mut values = HashMap::new();
    values.insert("divine".to_string(), 1.0);
    values.insert("exalted".to_string(), 0.1);
    values.insert("chaos".to_string(), 0.01);
    Rates { primary: "divine".into(), values }
}

#[test]
fn summary_reports_the_spread_of_prices() {
    let mut ls = listings(&[10.0, 11.0, 12.0, 13.0, 14.0], "chaos");
    let sm = summarize(&mut ls, None, None, 0.4).unwrap();
    assert_eq!((sm.n, sm.min, sm.p25, sm.median, sm.max), (5, 10.0, 11.0, 12.0, 14.0));
    assert_eq!(sm.base, "chaos");
    assert_eq!(sm.dropped, 0);
    assert!(ls.iter().all(|l| !l.outlier));
}

#[test]
fn suspiciously_cheap_listings_are_flagged_and_excluded() {
    let mut ls = listings(&[1.0, 10.0, 11.0, 12.0, 13.0, 14.0], "chaos");
    let sm = summarize(&mut ls, None, None, 0.4).unwrap();
    assert!(ls[0].outlier);
    assert_eq!(sm.dropped, 1);
    assert_eq!((sm.n, sm.min, sm.median), (5, 10.0, 12.0));
}

#[test]
fn the_price_fixer_threshold_is_adjustable() {
    let mut ls = listings(&[6.0, 10.0, 11.0, 12.0, 13.0, 14.0], "chaos");
    // median 11.5: at 40% the cutoff is 4.6 (nothing flagged), at 60% it is 6.9 (the 6 is flagged).
    assert_eq!(summarize(&mut ls, None, None, 0.4).unwrap().dropped, 0);
    assert_eq!(summarize(&mut ls, None, None, 0.6).unwrap().dropped, 1);
}

#[test]
fn outliers_need_at_least_five_listings() {
    let mut ls = listings(&[1.0, 10.0, 11.0, 12.0], "chaos");
    assert_eq!(summarize(&mut ls, None, None, 0.4).unwrap().dropped, 0);
}

#[test]
fn without_rates_other_currencies_are_listed_as_unconverted() {
    let mut ls = listings(&[10.0, 11.0, 12.0, 13.0, 14.0], "chaos");
    ls.push(listing(1.0, "divine", None));
    let sm = summarize(&mut ls, None, None, 0.4).unwrap();
    assert_eq!(sm.n, 5);
    assert_eq!(sm.unconverted, vec![("divine".to_string(), 1)]);
}

#[test]
fn with_rates_every_currency_is_converted_to_one_unit() {
    let mut ls = vec![
        listing(100.0, "chaos", None),
        listing(10.0, "exalted", None),
        listing(1.0, "divine", None),
        listing(1.0, "divine", None),
        listing(1.0, "divine", None),
        listing(1.0, "mirror", None), // no rate for this one
    ];
    let r = rates();
    let sm = summarize(&mut ls, Some(&r), None, 0.4).unwrap();
    assert_eq!(sm.n, 5);
    assert!((sm.median - 1.0).abs() < 1e-9);
    assert!(ls[0].value.is_some() && ls[5].value.is_none());
    assert_eq!(sm.unconverted, vec![("mirror".to_string(), 1)]);
}

#[test]
fn old_listings_are_left_out_of_the_summary() {
    let day = 86_400;
    let mut ls = vec![
        listing(10.0, "chaos", Some(3600)),
        listing(11.0, "chaos", Some(3600)),
        listing(12.0, "chaos", Some(3600)),
        listing(1.0, "chaos", Some(30 * day)),
        listing(2.0, "chaos", Some(30 * day)),
    ];
    let sm = summarize(&mut ls, None, Some(7 * day), 0.4).unwrap();
    assert_eq!((sm.n, sm.stale_dropped, sm.max_age_days), (3, 2, 7));
    assert!(!sm.all_stale);
    assert!(ls[3].stale && ls[4].stale && !ls[0].stale);
}

#[test]
fn if_every_listing_is_old_they_are_all_counted_anyway() {
    let day = 86_400;
    let mut ls: Vec<Listing> = [10.0, 11.0, 12.0].iter().map(|a| listing(*a, "chaos", Some(30 * day))).collect();
    let sm = summarize(&mut ls, None, Some(7 * day), 0.4).unwrap();
    assert!(sm.all_stale);
    assert_eq!((sm.n, sm.stale_dropped), (3, 0));
}

#[test]
fn listings_without_a_price_give_no_summary() {
    let mut ls = vec![listing(0.0, "chaos", None)];
    assert!(summarize(&mut ls, None, None, 0.4).is_none());
}

#[test]
fn percentiles_interpolate_between_neighbours() {
    assert_eq!(percentile(&[1.0, 2.0, 3.0, 4.0, 5.0], 0.5), 3.0);
    assert_eq!(percentile(&[1.0, 2.0, 3.0, 4.0, 5.0], 0.25), 2.0);
    assert_eq!(percentile(&[10.0, 20.0], 0.5), 15.0);
    assert_eq!(percentile(&[7.0], 0.9), 7.0);
}

#[test]
fn rates_come_from_the_poe_ninja_overview() {
    let v = json!({
        "core": {"primary": "divine"},
        "lines": [
            {"id": "Chaos", "primaryValue": 0.01},
            {"id": "exalted", "primaryValue": 0.1},
            {"id": "broken", "primaryValue": 0.0}
        ]
    });
    let r = parse_rates(&v).unwrap();
    assert_eq!(r.primary, "divine");
    assert_eq!(r.values.len(), 3); // chaos, exalted, and the primary itself; the zero is skipped
    assert_eq!(r.values["chaos"], 0.01);
    assert_eq!(r.values["divine"], 1.0);

    let object_primary = json!({"core": {"primary": {"id": "Divine"}}, "lines": [{"id": "chaos", "primaryValue": 0.01}]});
    assert_eq!(parse_rates(&object_primary).unwrap().primary, "divine");

    assert!(parse_rates(&json!({"core": {"primary": "divine"}, "lines": []})).is_err());
}

#[test]
fn the_display_currency_is_the_largest_one_not_above_the_median() {
    let r = rates();
    assert_eq!(auto_unit(&r, 2.0).0, "divine");
    assert_eq!(auto_unit(&r, 0.5).0, "exalted");
    assert_eq!(auto_unit(&r, 0.001).0, "chaos"); // nothing is that cheap: use the smallest
    assert_eq!(unit_for(&r, "chaos", 2.0), ("chaos".to_string(), 0.01));
    assert_eq!(unit_for(&r, "mirror", 2.0).0, "divine"); // no rate for the choice: automatic
}

fn results_with(summary: Option<Summary>, rates: Option<Arc<Rates>>) -> Results {
    Results { title: "t".into(), total: 20, url: "u".into(), listings: vec![], summary, rates }
}

fn summary(p25: f64, median: f64) -> Summary {
    Summary {
        base: "chaos".into(),
        n: 5,
        min: 1.0,
        p25,
        median,
        max: 99.0,
        dropped: 0,
        stale_dropped: 0,
        all_stale: false,
        max_age_days: 0,
        unconverted: vec![],
    }
}

#[test]
fn headline_shows_a_range_or_a_single_value() {
    let r = results_with(Some(summary(11.0, 12.0)), None);
    assert_eq!(summary_headline(&r, "auto").as_deref(), Some("≈ 11–12 chaos"));
    let single = results_with(Some(summary(12.0, 12.0)), None);
    assert_eq!(summary_headline(&single, "auto").as_deref(), Some("≈ 12 chaos"));
    assert_eq!(summary_headline(&results_with(None, None), "auto"), None);
}

#[test]
fn headline_converts_with_exchange_rates() {
    // Values are stored in divine; 0.5 divine is 50 chaos at 0.01 divine each.
    let r = results_with(Some(summary(0.5, 0.5)), Some(Arc::new(rates())));
    assert_eq!(summary_headline(&r, "chaos").as_deref(), Some("≈ 50 chaos"));
}

// ───────────────────────── Numbers, times and dates ─────────────────────────

#[test]
fn numbers_are_formatted_for_reading() {
    assert_eq!(fmt_num(16.0), "16");
    assert_eq!(fmt_num(2.5), "2.5");
    assert_eq!(fmt_num(2.03), "2");
    assert_eq!(fmt_val(12.4), "12");
    assert_eq!(fmt_val(3.14159), "3.1");
    assert_eq!(fmt_val(0.456), "0.46");
    assert_eq!(fmt_val(1.0), "1.0");
    assert_eq!(fmt_amount(5.0), "5");
    assert_eq!(fmt_amount(0.5), "0.5");
}

#[test]
fn timestamps_are_read_as_utc() {
    assert_eq!(parse_iso("2026-11-26T05:26:12Z"), Some(1_795_670_772));
    assert_eq!(parse_iso("1970-01-01T00:00:00Z"), Some(0));
    assert_eq!(parse_iso("2024-02-29T23:59:59Z"), Some(1_709_251_199)); // a leap day
    assert_eq!(parse_iso("2026-01-01T00:00:00.123+02:00"), Some(1_767_225_600)); // suffix ignored
    assert_eq!(parse_iso("not a timestamp"), None);
    assert_eq!(parse_iso("abcdefghijklmnopqrstuvw"), None);
    assert_eq!(parse_iso(""), None);
}

#[test]
fn ages_use_the_largest_sensible_unit() {
    let now = now_secs();
    assert_eq!(ago(now), "just now");
    assert_eq!(ago(now - 120), "2 min ago");
    assert_eq!(ago(now - 2 * 3600), "2 h ago");
    assert_eq!(ago(now - 3 * 86_400), "3 d ago");
}

// ───────────────────────── Rate limiting ─────────────────────────

fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
    let mut h = HeaderMap::new();
    for (k, v) in pairs {
        h.insert(*k, HeaderValue::from_static(*v));
    }
    h
}

#[test]
fn rate_limit_headers_are_parsed_into_triples() {
    let h = headers(&[("x-rate-limit-ip", "8:10:60,15:60:120")]);
    assert_eq!(parse_triplets(&h, "x-rate-limit-ip"), vec![(8, 10, 60), (15, 60, 120)]);
    assert!(parse_triplets(&h, "x-rate-limit-account").is_empty());
    let bad = headers(&[("x-rate-limit-ip", "8:10,oops,3:4:5")]);
    assert_eq!(parse_triplets(&bad, "x-rate-limit-ip"), vec![(3, 4, 5)]);
}

#[test]
fn the_limiter_waits_once_a_window_is_full() {
    let lim = Limiter::default();
    lim.record("search", &headers(&[("x-rate-limit-ip", "2:10:60")]), StatusCode::OK);
    assert_eq!(lim.wait_time("search"), Duration::ZERO);
    lim.acquire("search", &|_| {});
    lim.acquire("search", &|_| {});
    let wait = lim.wait_time("search");
    assert!(wait > Duration::from_secs(8) && wait <= Duration::from_millis(10_200), "waited {wait:?}");
    // A different endpoint has its own history.
    assert_eq!(lim.wait_time("fetch"), Duration::ZERO);
}

#[test]
fn the_limiter_honours_retry_after_and_restrictions() {
    let lim = Limiter::default();
    lim.record("fetch", &headers(&[("retry-after", "5")]), StatusCode::TOO_MANY_REQUESTS);
    let wait = lim.wait_time("fetch");
    assert!(wait > Duration::from_secs(4) && wait <= Duration::from_secs(5), "waited {wait:?}");

    let restricted = Limiter::default();
    restricted.record("search", &headers(&[("x-rate-limit-ip-state", "1:10:30")]), StatusCode::OK);
    assert!(restricted.wait_time("search") > Duration::from_secs(25));
}

// ───────────────────────── Window helpers ─────────────────────────

#[test]
fn the_preview_shrinks_when_too_tall() {
    let mut overflow: Option<(f32, f32)> = None;
    let next = next_tooltip_scale(1.0, 600.0, 400.0, &mut overflow);
    assert!(next < 1.0 && next >= TOOLTIP_MIN_SCALE);
    assert_eq!(overflow, Some((1.0, 400.0)), "the failed size is remembered");
}

#[test]
fn the_preview_grows_only_when_there_is_room() {
    let mut overflow: Option<(f32, f32)> = None;
    assert!(next_tooltip_scale(0.8, 200.0, 400.0, &mut overflow) > 0.8);
    assert_eq!(next_tooltip_scale(0.8, 395.0, 400.0, &mut overflow), 0.8);
    assert_eq!(next_tooltip_scale(1.0, 300.0, 400.0, &mut overflow), 1.0); // already full size
    assert_eq!(next_tooltip_scale(0.8, 0.0, 400.0, &mut overflow), 0.8); // nothing measured yet
}

#[test]
fn the_preview_does_not_grow_back_to_a_size_that_overflowed() {
    // 0.9 overflowed for this list height, so 0.875 must not creep back up to it, even though the
    // prediction says it would fit. This is what stops the card flickering.
    let mut overflow = Some((0.9_f32, 400.0_f32));
    assert_eq!(next_tooltip_scale(0.875, 380.0, 400.0, &mut overflow), 0.875);
    // With a different list height the memory no longer applies.
    assert!(next_tooltip_scale(0.875, 380.0, 460.0, &mut overflow) > 0.875);
}

// ───────────────────────── Settings and folders ─────────────────────────

#[test]
fn match_modes_survive_saving_and_loading() {
    for m in [MatchMode::All, MatchMode::AtLeast, MatchMode::Weighted] {
        assert!(MatchMode::from_key(m.key()) == m);
    }
    assert!(MatchMode::from_key("something else") == MatchMode::All);
}

#[test]
fn default_settings_are_the_documented_ones() {
    let d = Settings::default();
    assert_eq!(d.history_max, HISTORY_MAX);
    assert_eq!((d.outlier_pct, d.rates_refresh_min), (40, 30));
    assert!(d.auto_clip && d.stall_log && d.vsync);
    assert!(!d.auto_search && !d.check_unique_mods && !d.use_age_filter);
    assert!(d.mode == MatchMode::All);
}

#[test]
fn data_folders_follow_the_home_folder_when_no_xdg_variable_is_set() {
    if let Some(home) = std::env::var_os("HOME") {
        let expected = PathBuf::from(home).join(".cache").join("poe2-pricecheck");
        assert_eq!(app_dir("POE2_TEST_VARIABLE_THAT_IS_NOT_SET", &[".cache"]), Some(expected));
    }
    let nested = app_dir("POE2_TEST_VARIABLE_THAT_IS_NOT_SET", &[".local", "share"]);
    if let Some(p) = nested {
        assert!(p.ends_with(".local/share/poe2-pricecheck"));
    }
}