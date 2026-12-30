use super::*;

const OPUS: &str = "claude-opus-5";
const HAIKU: &str = "claude-haiku-4.5";
const GPT: &str = "gpt-5.6-sol";

fn sample(start: u64, end: u64, models: &[&str]) -> CatalogSample {
    CatalogSample::upstream(
        start,
        end,
        models.iter().map(|id| (*id).to_owned()).collect(),
    )
}

fn observe(catalog: &mut Catalog, id: &str, sample: CatalogSample) {
    assert!(catalog.record(id, &CatalogConfig::default(), sample));
}

fn issue(catalog: &mut Catalog, id: &str, at: u64, source: CatalogSource) {
    let mut failed = sample(at, at, &[]);
    failed.source = source;
    observe(catalog, id, failed);
}

fn view(catalog: &Catalog, id: &str, now: u64) -> CatalogView {
    catalog.view(id, &CatalogConfig::default(), now)
}

fn proof(catalog: &Catalog, scope: &[&str], now: u64) -> Proof {
    catalog.proof(
        &scope.iter().map(|id| id.to_string()).collect::<Vec<_>>(),
        &CatalogConfig::default(),
        &FailoverConfig::default(),
        now,
    )
}

#[test]
fn group_confirmation_is_not_identity_release_and_survives_restart() {
    let mut catalog = Catalog::default();
    observe(&mut catalog, "claude", sample(0, 1, &[OPUS, GPT]));
    for (start, end) in [(10, 20), (5020, 5030)] {
        for id in ["claude", "gpt"] {
            observe(&mut catalog, id, sample(start, end, &[GPT]));
        }
    }
    assert_eq!(
        proof(&catalog, &["claude", "gpt"], 5030).status,
        ProofStatus::Absent
    );
    assert_eq!(
        view(&catalog, "gpt", 5030).group,
        Some(AccountGroup::NonClaude)
    );
    let pending = view(&catalog, "claude", 5030);
    assert_eq!(pending.status, CatalogStatus::Pending);
    assert!(pending.protected && pending.group.is_none());
    assert_eq!(pending.confirmations, 1);
    assert_eq!(pending.models, [GPT]);
    let mut catalog: Catalog =
        serde_json::from_slice(&serde_json::to_vec(&catalog).unwrap()).unwrap();
    assert!(!view(&catalog, "claude", 20_019).refresh_due);
    assert!(view(&catalog, "claude", 20_020).refresh_due);
    observe(&mut catalog, "claude", sample(20_019, 20_020, &[GPT]));
    assert_eq!(
        view(&catalog, "claude", 20_020).status,
        CatalogStatus::Pending
    );
    observe(&mut catalog, "claude", sample(20_020, 20_100, &[GPT]));
    let released = view(&catalog, "claude", 20_100);
    assert_eq!(released.group, Some(AccountGroup::NonClaude));
    assert!(!released.protected && released.seen_claude);
    observe(
        &mut catalog,
        "claude",
        sample(20_101, 20_200, &[HAIKU, GPT]),
    );
    let restored = view(&catalog, "claude", 20_200);
    assert_eq!(restored.group, Some(AccountGroup::Claude));
    assert_eq!(restored.confirmations, 0);
    assert!(!restored.models.iter().any(|model| model == OPUS));
}

#[test]
fn shorter_gap_preserves_stronger_evidence_but_cannot_be_reused_as_a_long_gap() {
    let old = CatalogConfig {
        refresh_seconds: 300,
        confirmation_interval_seconds: 300,
        ..Default::default()
    };
    let mut catalog = Catalog::default();
    for id in ["released", "pending"] {
        assert!(catalog.record(id, &old, sample(1, 2, &[OPUS, GPT])));
        assert!(catalog.record(id, &old, sample(3, 4, &[GPT])));
    }
    assert!(catalog.record("released", &old, sample(300_004, 300_005, &[GPT])));
    let mut catalog: Catalog =
        serde_json::from_slice(&serde_json::to_vec(&catalog).unwrap()).unwrap();
    assert_eq!(
        view(&catalog, "released", 300_006).status,
        CatalogStatus::NonClaude
    );
    observe(&mut catalog, "released", sample(300_007, 300_008, &[GPT]));
    assert_eq!(
        catalog.view("released", &old, 300_008).status,
        CatalogStatus::NonClaude
    );

    observe(&mut catalog, "pending", sample(20_003, 20_004, &[GPT]));
    assert_eq!(
        view(&catalog, "pending", 20_004).status,
        CatalogStatus::Pending
    );
    observe(&mut catalog, "pending", sample(20_004, 20_005, &[GPT]));
    assert_eq!(
        view(&catalog, "pending", 20_005).status,
        CatalogStatus::NonClaude
    );
    assert_eq!(
        catalog.view("pending", &old, 20_005).status,
        CatalogStatus::Pending
    );
    assert!(catalog.record("pending", &old, sample(20_006, 20_007, &[GPT])));
    assert_eq!(catalog.view("pending", &old, 20_007).confirmations, 1);
}

#[test]
fn release_does_not_count_aged_or_interrupted_positive_evidence() {
    let mut catalog = Catalog::default();
    observe(&mut catalog, "a", sample(1, 2, &[OPUS]));
    observe(&mut catalog, "a", sample(3, 4, &[GPT]));
    issue(&mut catalog, "a", 500, CatalogSource::Fallback);
    assert_eq!(view(&catalog, "a", 500).confirmations, 1);
    observe(&mut catalog, "a", sample(700, 701, &[HAIKU]));
    observe(&mut catalog, "a", sample(300_010, 300_020, &[GPT]));
    assert_eq!(view(&catalog, "a", 300_020).confirmations, 1);
    assert_eq!(view(&catalog, "a", 1_200_020).status, CatalogStatus::Stale);
    observe(&mut catalog, "a", sample(1_200_021, 1_200_030, &[GPT]));
    assert_eq!(view(&catalog, "a", 1_200_030).confirmations, 1);
    observe(&mut catalog, "a", sample(1_500_030, 1_500_031, &[]));
    assert_eq!(view(&catalog, "a", 1_500_031).status, CatalogStatus::Empty);
    assert!(view(&catalog, "a", 1_500_031).protected);
}

#[test]
fn explicit_empty_is_a_proof_but_never_a_target() {
    let mut catalog = Catalog::default();
    for at in [0, 5000] {
        observe(&mut catalog, "empty", sample(at, at, &[]));
        issue(&mut catalog, "invalid", at, CatalogSource::Invalid);
        issue(&mut catalog, "static", at, CatalogSource::Static);
        issue(&mut catalog, "fallback", at, CatalogSource::Fallback);
        observe(
            &mut catalog,
            "new",
            sample(at, at, &[GPT, "unidentified-family"]),
        );
    }
    assert_eq!(
        proof(&catalog, &["empty"], 5000).status,
        ProofStatus::Absent
    );
    assert_eq!(proof(&catalog, &[], 5000).status, ProofStatus::Unknown);
    for id in ["invalid", "static", "fallback", "new", "not-seen"] {
        assert_eq!(
            proof(&catalog, &["empty", id], 5000).status,
            ProofStatus::Unknown
        );
        assert!(view(&catalog, id, 5000).group.is_none());
    }
    assert_eq!(view(&catalog, "empty", 5000).group, None);
}

#[test]
fn any_actual_claude_blocks_group_absence_even_when_its_model_is_outside_the_request() {
    let mut catalog = Catalog::default();
    for at in [10, 5020] {
        observe(&mut catalog, "a", sample(at, at + 1, &[HAIKU]));
        observe(&mut catalog, "b", sample(at, at + 1, &[GPT]));
    }
    assert_eq!(proof(&catalog, &["b"], 5021).status, ProofStatus::Absent);
    let both = proof(&catalog, &["a", "a", "b"], 5021);
    assert_eq!(both.status, ProofStatus::Present);
    assert_eq!(both.scope_size, 2);
    assert_eq!(both.confirmed, 2);
    assert_eq!(both.first_positive_ms, Some(11));
    assert_eq!(both.last_positive_ms, Some(5021));
    let partial = proof(&catalog, &["a", "x"], 5021);
    assert_eq!(partial.status, ProofStatus::Present);
    assert_eq!(partial.confirmed, 1);
}

#[test]
fn ordered_rounds_need_full_coverage_and_an_end_to_start_gap() {
    let mut catalog = Catalog::default();
    let scope = &["a", "b"];
    observe(&mut catalog, "a", sample(0, 100, &[GPT]).in_round(1));
    observe(&mut catalog, "b", sample(101, 200, &[GPT]).in_round(1));
    assert_eq!(proof(&catalog, scope, 200).pending_since_ms, Some(200));
    observe(&mut catalog, "a", sample(5199, 5201, &[GPT]).in_round(2));
    observe(&mut catalog, "b", sample(5200, 5202, &[GPT]).in_round(2));
    assert_eq!(proof(&catalog, scope, 5202).status, ProofStatus::Pending);
    for id in scope {
        observe(&mut catalog, id, sample(5300, 5301, &[GPT]).scoped());
    }
    assert_eq!(proof(&catalog, scope, 5301).status, ProofStatus::Pending);
    observe(&mut catalog, "a", sample(5400, 5500, &[GPT]).in_round(3));
    assert_eq!(proof(&catalog, scope, 5500).status, ProofStatus::Pending);
    observe(&mut catalog, "b", sample(5600, 5700, &[GPT]).in_round(3));
    let confirmed = proof(&catalog, scope, 5700);
    assert_eq!(confirmed.status, ProofStatus::Absent);
    assert_eq!(confirmed.started_ms, Some(0));
    assert_eq!(confirmed.finished_ms, Some(5700));
    assert_eq!(confirmed.valid_until_ms, Some(905_500));
    observe(
        &mut catalog,
        "a",
        sample(200_000, 200_100, &[GPT]).in_round(4),
    );
    assert_eq!(
        proof(&catalog, scope, 200_100).valid_until_ms,
        Some(905_500)
    );
    assert_ne!(proof(&catalog, scope, 905_500).status, ProofStatus::Absent);
}

#[test]
fn missing_identity_or_expired_first_sweep_cannot_be_spliced_into_a_proof() {
    let mut catalog = Catalog::default();
    let ids: Vec<_> = (0..120).map(|n| format!("id-{n}")).collect();
    let cfg = CatalogConfig::default();
    let rule = FailoverConfig::default();
    for (i, id) in ids.iter().enumerate() {
        observe(&mut catalog, id, sample(0, 60_001, &[GPT]));
        observe(&mut catalog, id, sample(70_000, 70_001, &[GPT]));
        if i != 119 {
            observe(&mut catalog, id, sample(80_000, 80_001, &[GPT]));
        }
    }
    assert_eq!(
        catalog.proof(&ids, &cfg, &rule, 80_001).status,
        ProofStatus::Pending
    );
    assert_eq!(
        catalog.proof(&ids[..119], &cfg, &rule, 80_001).status,
        ProofStatus::Absent
    );
    observe(
        &mut catalog,
        &ids[119],
        sample(80_002, 80_010, &[GPT]).in_round(80_000),
    );
    assert_eq!(
        catalog.proof(&ids, &cfg, &rule, 80_010).status,
        ProofStatus::Absent
    );
    observe(
        &mut catalog,
        &ids[0],
        sample(82_000, 82_010, &[OPUS]).scoped(),
    );
    assert_eq!(
        catalog.proof(&ids, &cfg, &rule, 82_010).status,
        ProofStatus::Present
    );
    observe(
        &mut catalog,
        &ids[0],
        sample(82_020, 82_030, &[GPT]).scoped(),
    );
    assert_eq!(
        catalog.proof(&ids, &cfg, &rule, 82_030).status,
        ProofStatus::Pending
    );
}

#[test]
fn failed_scans_do_not_grant_or_extend_permissions() {
    let mut catalog = Catalog::default();
    let scope = &["a"];
    observe(&mut catalog, "a", sample(0, 1, &[GPT]));
    issue(&mut catalog, "a", 5, CatalogSource::Fallback);
    observe(&mut catalog, "a", sample(5001, 5100, &[GPT]));
    assert_eq!(proof(&catalog, scope, 5100).status, ProofStatus::Pending);
    observe(&mut catalog, "a", sample(10_100, 10_200, &[GPT]));
    assert_eq!(proof(&catalog, scope, 10_200).status, ProofStatus::Absent);
    issue(&mut catalog, "a", 11_000, CatalogSource::Fallback);
    assert_eq!(proof(&catalog, scope, 11_000).valid_until_ms, Some(910_200));
    issue(&mut catalog, "a", 12_000, CatalogSource::Invalid);
    assert_eq!(proof(&catalog, scope, 12_000).status, ProofStatus::Unknown);
    issue(&mut catalog, "a", 13_000, CatalogSource::Unauthorized);
    assert_eq!(
        view(&catalog, "a", 13_000).status,
        CatalogStatus::Unauthorized
    );
    assert!(view(&catalog, "a", 13_000).models.is_empty());
}

#[test]
fn stale_replayed_or_replaced_observations_do_not_revoke_newer_evidence() {
    let mut catalog = Catalog::default();
    let cfg = CatalogConfig::default();
    observe(&mut catalog, "a", sample(100, 150, &[OPUS]));
    for (start, end) in [(0, 200), (100, 150), (101, 149), (201, 200)] {
        assert!(!catalog.record("a", &cfg, sample(start, end, &[GPT])));
    }
    assert_eq!(view(&catalog, "a", 300).group, Some(AccountGroup::Claude));
    catalog.invalidate("a", 300);
    assert!(!catalog.record("a", &cfg, sample(299, 310, &[GPT])));
    observe(&mut catalog, "a", sample(301, 311, &[GPT]));
    catalog.migrate("a", "verified");
    assert_eq!(
        view(&catalog, "verified", 311).status,
        CatalogStatus::Pending
    );
    observe(&mut catalog, "b", sample(500, 550, &[GPT]));
    catalog.migrate("b", "verified");
    let merged = view(&catalog, "verified", 550);
    assert!(merged.group.is_none() && merged.protected);
}

#[test]
fn access_denial_needs_new_real_success_after_rereading_the_catalog() {
    let mut catalog = Catalog::default();
    let cfg = CatalogConfig::default();
    observe(&mut catalog, "a", sample(0, 10, &[OPUS, HAIKU]));
    catalog.reject_model("a", OPUS, 20, 200);
    catalog.model_success("a", OPUS, 10, 21);
    assert_eq!(view(&catalog, "a", 21).blocked, [OPUS]);
    assert!(view(&catalog, "a", 21).refresh_due);
    assert_eq!(
        catalog.model_access("a", HAIKU, &cfg, 30),
        ModelAccess::Allowed
    );
    assert_eq!(
        catalog.model_access("a", OPUS, &cfg, 201),
        ModelAccess::Blocked
    );
    observe(&mut catalog, "a", sample(201, 210, &[OPUS, HAIKU]));
    assert_eq!(view(&catalog, "a", 210).trials, [OPUS]);
    catalog.reject_model("a", OPUS, 215, 300);
    catalog.model_success("a", OPUS, 211, 220);
    observe(&mut catalog, "a", sample(230, 235, &[OPUS, HAIKU]));
    assert_eq!(
        catalog.model_access("a", OPUS, &cfg, 299),
        ModelAccess::Blocked
    );
    assert_eq!(
        catalog.model_access("a", OPUS, &cfg, 300),
        ModelAccess::Trial
    );
    catalog.model_success("a", OPUS, 300, 350);
    assert_eq!(
        catalog.model_access("a", OPUS, &cfg, 350),
        ModelAccess::Allowed
    );
}

#[test]
fn late_success_before_proof_does_not_reopen_but_contradictory_new_success_invalidates() {
    let mut catalog = Catalog::default();
    for at in [100, 6000] {
        observe(&mut catalog, "a", sample(at, at + 1, &[GPT]));
    }
    catalog.model_success("a", OPUS, 90, 7000);
    assert_eq!(proof(&catalog, &["a"], 7000).status, ProofStatus::Absent);
    catalog.model_success("a", OPUS, 7001, 7010);
    assert_eq!(proof(&catalog, &["a"], 7010).status, ProofStatus::Unknown);
    assert!(view(&catalog, "a", 7010).protected);
}

#[test]
fn an_empty_snapshot_needs_a_matching_second_empty_result() {
    let mut catalog = Catalog::default();
    observe(&mut catalog, "a", sample(0, 1, &[GPT]));
    observe(&mut catalog, "a", sample(5001, 5010, &[]));
    assert_eq!(proof(&catalog, &["a"], 5010).status, ProofStatus::Pending);
    observe(&mut catalog, "a", sample(10_010, 10_020, &[]));
    assert_eq!(proof(&catalog, &["a"], 10_020).status, ProofStatus::Absent);
    assert_eq!(view(&catalog, "a", 10_020).status, CatalogStatus::Empty);
}

#[test]
fn invalid_pages_then_outage_cannot_restore_earlier_negatives() {
    let mut catalog = Catalog::default();
    for at in [1, 5001] {
        observe(&mut catalog, "a", sample(at, at, &[GPT]));
    }
    issue(&mut catalog, "a", 5002, CatalogSource::Invalid);
    issue(&mut catalog, "a", 5003, CatalogSource::Fallback);
    assert_eq!(proof(&catalog, &["a"], 5003).status, ProofStatus::Unknown);
    // Existing individual eligibility only survives its original TTL.
    assert_eq!(view(&catalog, "a", 5003).status, CatalogStatus::NonClaude);
    assert_eq!(view(&catalog, "a", 905_001).status, CatalogStatus::Stale);
    observe(&mut catalog, "a", sample(11_000, 11_001, &[GPT]));
    assert_eq!(proof(&catalog, &["a"], 11_001).status, ProofStatus::Pending);
}

#[test]
fn fast_common_scans_keep_a_bounded_anchor_across_the_confirmation_gap() {
    let mut catalog = Catalog::default();
    for at in (0..=30_000).step_by(1000) {
        for id in ["a", "b"] {
            observe(&mut catalog, id, sample(at, at, &[GPT]));
        }
    }
    let rule = FailoverConfig {
        absence_recheck_seconds: 30,
        ..Default::default()
    };
    let proof = catalog.proof(
        &["a".into(), "b".into()],
        &CatalogConfig::default(),
        &rule,
        30_000,
    );
    assert_eq!(proof.status, ProofStatus::Absent);
    assert_eq!(proof.started_ms, Some(0));
    assert_eq!(proof.finished_ms, Some(30_000));
    assert!(catalog
        .entries
        .values()
        .all(|entry| entry.negatives.len() <= MAX_ROUNDS));
}

#[test]
fn a_model_denial_requires_a_newer_catalog_and_a_newly_started_generation() {
    let mut catalog = Catalog::default();
    observe(&mut catalog, "a", sample(0, 10, &[OPUS]));
    catalog.reject_model("a", OPUS, 11, 20);
    catalog.model_success("a", OPUS, 21, 30);
    assert_eq!(view(&catalog, "a", 30).blocked, [OPUS]);
    observe(&mut catalog, "a", sample(31, 40, &[OPUS]));
    catalog.model_success("a", OPUS, 32, 41);
    assert_eq!(view(&catalog, "a", 41).trials, [OPUS]);
    catalog.model_success("a", OPUS, 42, 50);
    assert!(view(&catalog, "a", 50).trials.is_empty());
}

#[test]
fn longer_ttl_cannot_extend_existing_evidence_and_shorter_ttl_is_immediate() {
    let mut catalog = Catalog::default();
    for at in [0, 5000] {
        observe(&mut catalog, "a", sample(at, at, &[GPT]));
    }
    let ids = &["a".to_owned()];
    let cfg = CatalogConfig {
        max_stale_seconds: 1800,
        ..Default::default()
    };
    assert_eq!(
        catalog
            .proof(ids, &cfg, &FailoverConfig::default(), 905_000)
            .status,
        ProofStatus::Unknown
    );
    assert_eq!(
        catalog.view("a", &cfg, 905_000).status,
        CatalogStatus::Stale
    );
    let cfg = CatalogConfig {
        max_stale_seconds: 300,
        ..Default::default()
    };
    assert_eq!(
        catalog
            .proof(ids, &cfg, &FailoverConfig::default(), 305_000)
            .status,
        ProofStatus::Unknown
    );
}

#[test]
fn configured_ttl_cannot_extend_catalog_or_full_proof_past_fifteen_minutes() {
    let cfg = CatalogConfig {
        max_stale_seconds: 3_600,
        ..Default::default()
    };
    let mut catalog = Catalog::default();
    let ids = ["a".to_owned()];
    let rule = FailoverConfig::default();
    for at in [1, 5_001] {
        assert!(catalog.record("a", &cfg, sample(at, at, &[GPT])));
    }
    let proof = catalog.proof(&ids, &cfg, &rule, 905_000);
    assert_eq!(proof.status, ProofStatus::Absent);
    assert_eq!(proof.valid_until_ms, Some(905_001));
    assert_eq!(
        catalog.view("a", &cfg, 905_001).status,
        CatalogStatus::Stale
    );
    assert_eq!(
        catalog.proof(&ids, &cfg, &rule, 905_001).status,
        ProofStatus::Unknown
    );
    // A newer scoped request may refresh this account, but cannot
    // refresh a whole-service proof left over from an older checkpoint.
    let entry = catalog.entries.get_mut("a").unwrap();
    entry.verified.as_mut().unwrap().valid_until_ms = 3_605_001;
    for negative in &mut entry.negatives {
        negative.valid_until_ms = 3_605_001;
    }
    assert_eq!(
        catalog.view("a", &cfg, 905_001).status,
        CatalogStatus::Stale
    );
    assert!(catalog.record("a", &cfg, sample(904_000, 904_001, &[GPT]).scoped()));
    assert_eq!(
        catalog.proof(&ids, &cfg, &rule, 905_001).status,
        ProofStatus::Pending
    );
}

#[test]
fn outage_requires_an_independent_pair_to_renew_a_still_valid_proof() {
    let mut catalog = Catalog::default();
    for at in [1, 5001] {
        observe(&mut catalog, "a", sample(at, at, &[GPT]));
    }
    issue(&mut catalog, "a", 5100, CatalogSource::Fallback);
    let interrupted = proof(&catalog, &["a"], 5100);
    assert!(interrupted.renewal_due);
    assert!(interrupted.pending_since_ms.is_none());
    assert_eq!(interrupted.status, ProofStatus::Absent);
    observe(&mut catalog, "a", sample(10_100, 10_100, &[GPT]));
    let first = proof(&catalog, &["a"], 10_100);
    assert!(first.renewal_due);
    assert_eq!(first.pending_since_ms, Some(10_100));
    assert_eq!(first.valid_until_ms, interrupted.valid_until_ms);
    observe(&mut catalog, "a", sample(15_100, 15_100, &[GPT]));
    let renewed = proof(&catalog, &["a"], 15_100);
    assert!(!renewed.renewal_due);
    assert_eq!(renewed.status, ProofStatus::Absent);
    assert_eq!(renewed.valid_until_ms, Some(915_100));
}

#[test]
fn equivalent_spelling_does_not_clear_a_denial_or_block_a_different_version() {
    let mut catalog = Catalog::default();
    let old = "claude-opus-5.5";
    let current = "claude-opus-5-5";
    observe(&mut catalog, "a", sample(0, 1, &[OPUS, old]));
    catalog.reject_model("a", old, 5, 100);
    observe(&mut catalog, "a", sample(10, 20, &[OPUS, current]));
    assert_eq!(view(&catalog, "a", 20).blocked, [current]);
    assert_eq!(view(&catalog, "a", 100).trials, [current]);
    catalog.model_success("a", current, 100, 101);
    assert!(view(&catalog, "a", 101).trials.is_empty());
}

#[test]
fn auto_never_certifies_a_named_claude_or_an_unprotected_gpt_account() {
    assert!(is_claude_or_auto("AuTo"));
    assert!(is_claude_or_auto(OPUS));
    assert!(!is_claude("auto"));
    assert!(!is_claude_or_auto(GPT));
    assert!(!is_claude_or_auto("auto-preview"));
    let mut catalog = Catalog::default();
    for at in [10, 5020] {
        observe(&mut catalog, "a", sample(at, at + 1, &["auto"]));
    }
    assert_eq!(view(&catalog, "a", 5021).status, CatalogStatus::Ambiguous);
    assert_eq!(proof(&catalog, &["a"], 5021).status, ProofStatus::Unknown);
    observe(&mut catalog, "a", sample(5030, 5031, &["AUTO", GPT]));
    let mixed = view(&catalog, "a", 5031);
    assert_eq!(mixed.status, CatalogStatus::Ambiguous);
    assert!(mixed.protected && mixed.group.is_none() && !mixed.seen_claude);
    assert_eq!(proof(&catalog, &["a"], 5031).status, ProofStatus::Unknown);
    assert_eq!(
        catalog.model_access("a", GPT, &CatalogConfig::default(), 5031),
        ModelAccess::Blocked
    );
    observe(&mut catalog, "a", sample(5040, 5041, &["auto", HAIKU]));
    assert_eq!(view(&catalog, "a", 5041).status, CatalogStatus::Claude);
    assert_eq!(proof(&catalog, &["a"], 5041).first_positive_ms, Some(5041));
}

#[test]
fn auto_return_interrupts_both_absence_checks_without_claiming_claude_recovery() {
    let mut catalog = Catalog::default();
    observe(&mut catalog, "a", sample(0, 1, &["auto", OPUS, GPT]));
    for at in [10, 5010] {
        observe(&mut catalog, "a", sample(at, at, &[GPT]));
    }
    assert_eq!(view(&catalog, "a", 5010).status, CatalogStatus::Pending);
    assert_eq!(proof(&catalog, &["a"], 5010).status, ProofStatus::Absent);
    observe(
        &mut catalog,
        "a",
        sample(6000, 6001, &[GPT, "auto"]).scoped(),
    );
    let interrupted = proof(&catalog, &["a"], 6001);
    assert_eq!(interrupted.status, ProofStatus::Unknown);
    assert_eq!(interrupted.last_positive_ms, Some(1));
    assert_eq!(interrupted.first_positive_ms, None);
    assert_eq!(view(&catalog, "a", 6001).confirmations, 0);
    observe(&mut catalog, "a", sample(20_010, 20_011, &[GPT]));
    assert_eq!(proof(&catalog, &["a"], 20_011).status, ProofStatus::Pending);
    assert_eq!(view(&catalog, "a", 20_011).status, CatalogStatus::Pending);
    observe(&mut catalog, "a", sample(40_011, 40_012, &[GPT]));
    assert_eq!(view(&catalog, "a", 40_012).status, CatalogStatus::NonClaude);
    observe(&mut catalog, "a", sample(40_013, 40_014, &[HAIKU, GPT]));
    assert_eq!(view(&catalog, "a", 40_014).status, CatalogStatus::Claude);
    assert_eq!(
        proof(&catalog, &["a"], 40_014).first_positive_ms,
        Some(40_014)
    );
}

#[test]
fn auto_only_history_survives_restart_and_identity_merge_without_a_claude_grant() {
    let mut catalog = Catalog::default();
    observe(&mut catalog, "uid", sample(0, 1, &["auto", GPT]));
    observe(&mut catalog, "email", sample(0, 1, &[GPT]));
    assert_eq!(view(&catalog, "email", 1).status, CatalogStatus::NonClaude);
    catalog.migrate("email", "uid");
    observe(&mut catalog, "uid", sample(2, 3, &[GPT]));
    let mut catalog: Catalog =
        serde_json::from_value(serde_json::to_value(catalog).unwrap()).unwrap();
    let pending = view(&catalog, "uid", 3);
    assert_eq!(pending.status, CatalogStatus::Pending);
    assert!(pending.protected && !pending.seen_claude);
    observe(&mut catalog, "uid", sample(20_003, 20_004, &[GPT]));
    let released = view(&catalog, "uid", 20_004);
    assert_eq!(released.status, CatalogStatus::NonClaude);
    assert!(!released.protected && !released.seen_claude);
    let absence = proof(&catalog, &["uid"], 20_004);
    assert_eq!(absence.status, ProofStatus::Absent);
    assert!(!absence.seen_claude);
}

#[test]
fn only_a_new_auto_success_contradicts_an_absence_and_never_proves_claude() {
    let mut catalog = Catalog::default();
    for at in [1, 5001] {
        observe(&mut catalog, "a", sample(at, at, &[GPT]));
    }
    catalog.model_success("a", "auto", 11, 5010);
    assert_eq!(proof(&catalog, &["a"], 5010).status, ProofStatus::Absent);
    assert_eq!(view(&catalog, "a", 5010).status, CatalogStatus::NonClaude);
    catalog.model_success("a", "AUTO", 5011, 5020);
    let interrupted = proof(&catalog, &["a"], 5020);
    assert_eq!(interrupted.status, ProofStatus::Unknown);
    assert!(!interrupted.seen_claude);
    assert_eq!(interrupted.last_positive_ms, None);
    assert!(view(&catalog, "a", 5020).refresh_due);
    observe(&mut catalog, "a", sample(5021, 5022, &[GPT]));
    assert_eq!(view(&catalog, "a", 5022).status, CatalogStatus::Pending);
    assert_eq!(proof(&catalog, &["a"], 5022).status, ProofStatus::Pending);
}

#[test]
fn legacy_auto_checkpoint_rechecks_unverifiable_negatives_but_keeps_raw_evidence() {
    let mut catalog = Catalog::default();
    for id in ["mixed", "former", "named"] {
        observe(&mut catalog, id, sample(0, 1, &[OPUS, GPT]));
    }
    for at in [10, 20_011] {
        for id in ["mixed", "former", "native"] {
            observe(&mut catalog, id, sample(at, at, &[GPT]));
        }
        observe(&mut catalog, "empty", sample(at, at, &[]));
    }
    catalog.reject_model("mixed", OPUS, 20_012, 90_000);
    let mut state = serde_json::to_value(catalog).unwrap();
    for entry in state["entries"].as_object_mut().unwrap().values_mut() {
        entry.as_object_mut().unwrap().remove("seen_auto");
    }
    // The old classifier stored these IDs as non_claude, with two
    // confirmations and two rounds that might both have included auto.
    state["entries"]["mixed"]["verified"]["models"] = serde_json::json!(["auto", GPT]);
    let mut catalog: Catalog = serde_json::from_value(state).unwrap();
    let mixed = view(&catalog, "mixed", 20_012);
    assert_eq!(mixed.status, CatalogStatus::Ambiguous);
    assert!(mixed.protected && mixed.seen_claude);
    assert_eq!(mixed.confirmations, 0);
    assert_eq!(
        proof(&catalog, &["mixed"], 20_012).status,
        ProofStatus::Unknown
    );
    assert!(catalog.unresolved_denials("mixed").any(|id| id == OPUS));
    assert_eq!(
        view(&catalog, "named", 20_012).status,
        CatalogStatus::Claude
    );
    assert_eq!(
        view(&catalog, "native", 20_012).status,
        CatalogStatus::NonClaude
    );
    assert_eq!(
        proof(&catalog, &["native"], 20_012).status,
        ProofStatus::Pending
    );
    assert_eq!(
        proof(&catalog, &["empty"], 20_012).status,
        ProofStatus::Absent
    );
    let former = view(&catalog, "former", 20_012);
    assert_eq!(former.status, CatalogStatus::Pending);
    assert_eq!(former.confirmations, 1);
    for id in ["mixed", "former", "native"] {
        observe(&mut catalog, id, sample(40_011, 40_012, &[GPT]));
    }
    assert_eq!(
        view(&catalog, "mixed", 40_012).status,
        CatalogStatus::Pending
    );
    assert_eq!(
        proof(&catalog, &["mixed"], 40_012).status,
        ProofStatus::Pending
    );
    assert_eq!(
        view(&catalog, "former", 40_012).status,
        CatalogStatus::NonClaude
    );
    assert_eq!(
        proof(&catalog, &["native", "former"], 40_012).status,
        ProofStatus::Absent
    );
}

#[test]
fn a_long_trial_survives_identical_refreshes_but_not_loss_and_reappearance() {
    for continuous in [true, false] {
        let mut catalog = Catalog::default();
        observe(&mut catalog, "a", sample(1, 2, &[OPUS, HAIKU]));
        catalog.reject_model("a", OPUS, 3, 10);
        observe(&mut catalog, "a", sample(4, 5, &[OPUS, HAIKU]));
        assert_eq!(view(&catalog, "a", 10).trials, [OPUS]);
        let during: &[&str] = if continuous { &[OPUS, HAIKU] } else { &[HAIKU] };
        observe(&mut catalog, "a", sample(12, 13, during));
        observe(&mut catalog, "a", sample(15, 16, &[OPUS, HAIKU]));
        catalog.model_success("a", OPUS, 10, 18);
        assert_eq!(view(&catalog, "a", 18).trials.is_empty(), continuous);
    }
}

#[test]
fn increasing_the_ttl_cannot_extend_a_pending_identity_release() {
    let mut catalog = Catalog::default();
    let mut cfg = CatalogConfig {
        max_stale_seconds: 10,
        confirmation_interval_seconds: 8,
        refresh_seconds: 5,
        ..Default::default()
    };
    for (at, model) in [(1, OPUS), (10, GPT), (5010, GPT)] {
        assert!(catalog.record("a", &cfg, sample(at, at, &[model])));
    }
    cfg.max_stale_seconds = 60;
    assert!(catalog.record("a", &cfg, sample(10_010, 10_011, &[GPT])));
    let view = catalog.view("a", &cfg, 10_011);
    assert_eq!(view.status, CatalogStatus::Pending);
    assert_eq!(view.confirmations, 1);
}

#[test]
fn mapped_scheduling_exact_evidence_fences_interruption_restoration_and_sibling_success() {
    let mut c = Catalog::default();
    let status = |c: &Catalog, now| {
        c.model_proof(
            &["a".into()],
            &CatalogConfig::default(),
            &FailoverConfig::default(),
            now,
            OPUS,
        )
    };
    observe(&mut c, "a", sample(0, 1, &[OPUS, HAIKU]));
    let mut old = serde_json::to_value(&c).unwrap();
    for field in ["scans", "seen_models", "positive_since"] {
        old["entries"]["a"].as_object_mut().unwrap().remove(field);
    }
    let mut c: Catalog = serde_json::from_value(old).unwrap();
    assert!(status(&c, 1).seen_claude);
    observe(&mut c, "a", sample(10, 20, &[HAIKU]));
    assert_eq!(status(&c, 20).status, ProofStatus::Pending);
    issue(&mut c, "a", 25, CatalogSource::Invalid);
    assert_eq!(status(&c, 25).status, ProofStatus::Unknown);
    observe(&mut c, "a", sample(5020, 5030, &[HAIKU]));
    assert_eq!(status(&c, 5030).status, ProofStatus::Pending);
    observe(&mut c, "a", sample(10030, 10040, &[HAIKU]));
    assert_eq!(status(&c, 10040).status, ProofStatus::Absent);
    assert_eq!(proof(&c, &["a"], 10040).status, ProofStatus::Present);
    assert!(c.last_claude_ids("a").contains(&OPUS.to_owned()));
    let mut c: Catalog = serde_json::from_value(serde_json::to_value(c).unwrap()).unwrap();
    assert_eq!(status(&c, 10040).status, ProofStatus::Absent);
    observe(&mut c, "a", sample(10041, 10042, &[OPUS]));
    observe(&mut c, "a", sample(10043, 10044, &[OPUS]));
    let p = status(&c, 10044);
    assert_eq!(p.status, ProofStatus::Present);
    assert_eq!(p.first_positive_ms, Some(10042));
    assert_eq!(p.last_positive_ms, Some(10044));
    issue(&mut c, "a", 10045, CatalogSource::Unauthorized);
    assert!(!status(&c, 10045).seen_claude);
}

#[test]
fn mapped_scheduling_same_millisecond_positive_cannot_supply_a_negative_round() {
    let mut c = Catalog::default();
    let status = |c: &Catalog, now| {
        c.model_proof(
            &["a".into()],
            &CatalogConfig::default(),
            &FailoverConfig::default(),
            now,
            OPUS,
        )
        .status
    };
    observe(&mut c, "a", sample(1, 1, &[OPUS, HAIKU]));
    observe(&mut c, "a", sample(5002, 5003, &[HAIKU]));
    assert_eq!(status(&c, 5003), ProofStatus::Pending);
    observe(&mut c, "a", sample(10004, 10005, &[HAIKU]));
    assert_eq!(status(&c, 10005), ProofStatus::Absent);
}
