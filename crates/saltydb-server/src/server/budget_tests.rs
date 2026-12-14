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
