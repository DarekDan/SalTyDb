use super::*;

/// The rule engine's budgets follow what the databases hold: an address
/// of each stored cell, at least 64 MB and 32 MB; and are not set in
/// the configuration unless given there, in MB.
#[test]
fn the_rule_engine_budgets_follow_the_cells_held() {
    assert_eq!(rule_set_budgets(0), (64 << 20, 32 << 20));
    assert_eq!(rule_set_budgets(1_000_000), (64 << 20, 32 << 20));
    assert_eq!(rule_set_budgets(10_000_000), (160_000_000, 80_000_000));
    assert_eq!(rule_set_budgets(100_000_000), (1_600_000_000, 800_000_000));
    assert_eq!(rule_set_budgets(usize::MAX).0, usize::MAX);
    let cfg = Config::from_json(r#"{"Server": {"Port": 1}}"#).unwrap();
    assert_eq!((cfg.server.rule_set_cache_mb, cfg.server.statement_set_cache_mb), (None, None));
    let cfg = Config::from_json(r#"{"Server": {"Port": 1, "RuleSetCacheMb": 300}}"#).unwrap();
    assert_eq!((cfg.server.rule_set_cache_mb, cfg.server.statement_set_cache_mb), (Some(300), None));
}

/// The rule leaves' budget follows what the databases hold, 32 bytes a
/// stored cell and at least 64 MB, within a quarter of the cache budget
/// where there is one; `RuleLeafCacheMb` fixes it (0: nothing kept).
#[test]
fn the_rule_leaves_budget_follows_the_cells_held_within_the_cache_budget() {
    let gb = 1usize << 30;
    assert_eq!(rule_leaf_budget(0, 4 * gb), 64 << 20);
    assert_eq!(rule_leaf_budget(1_000_000, 4 * gb), 64 << 20);
    assert_eq!(rule_leaf_budget(10_000_000, 4 * gb), 320_000_000);
    assert_eq!(rule_leaf_budget(100_000_000, 4 * gb), gb, "a quarter of 4 GB");
    assert_eq!(rule_leaf_budget(100_000_000, 0), 3_200_000_000, "no cache budget");
    assert_eq!(rule_leaf_budget(0, 128 << 20), 32 << 20);
    assert_eq!(rule_leaf_budget(usize::MAX, 0), usize::MAX);
    let cfg = Config::from_json(r#"{"Server": {"Port": 1}}"#).unwrap();
    assert_eq!(cfg.server.rule_leaf_cache_mb, None);
    let cfg = Config::from_json(r#"{"Server": {"Port": 1, "RuleLeafCacheMb": 0}}"#).unwrap();
    assert_eq!(cfg.server.rule_leaf_cache_mb, Some(0));
    let cfg = Config::from_json(r#"{"Server": {"Port": 1, "RuleLeafCacheMb": 512}}"#).unwrap();
    assert_eq!(cfg.server.rule_leaf_cache_mb, Some(512));
    // What is applied: the setting over what the databases hold.
    assert_eq!(rule_leaf_bytes(Some(512), 100_000_000, 4 * gb), 512 << 20);
    assert_eq!(rule_leaf_bytes(Some(0), 100_000_000, 4 * gb), 0);
    assert_eq!(rule_leaf_bytes(None, 10_000_000, 4 * gb), 320_000_000);
}
