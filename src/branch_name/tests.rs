use super::*;

#[test]
fn test_accepts_descriptive_multi_word_kebab_case_names() {
    let existing = ["main", "rate-limit-cache"];
    for name in [
        "rate-limit-cache-eviction",
        "branch-name-validation",
        "feat-new",
        "fix-http-2-timeout",
        "JIRA-1234-streaming-api",
        "upgrade-rust-2024-edition",
        "retry-2",
        "attempt-2",
        "test-runner",
        "new-worktree-command",
        "temp-dir-cleanup",
        "other-branch-2",
    ] {
        assert_eq!(validate_branch_name(name, &existing), Ok(()), "{name}");
    }
}

#[test]
fn test_rejects_leading_date_prefix() {
    for name in [
        "2026-04-task-1234",
        "2026-04-rate-limit",
        "202604-rate-limit",
        "20260413-fix-bug",
        "2026-04",
    ] {
        let err = validate_branch_name(name, &[]).expect_err(name);
        assert!(
            err.reasons.contains(&BranchNameReason::LeadingDatePrefix),
            "{name}: {:?}",
            err.reasons
        );
    }
}

#[test]
fn test_rejects_bare_ticket_id() {
    for name in ["JIRA-1234", "ABC-1", "ENG-999"] {
        let err = validate_branch_name(name, &[]).expect_err(name);
        assert_eq!(err.reasons, vec![BranchNameReason::BareTicketId], "{name}");
    }
}

#[test]
fn test_rejects_trailing_counter_after_generic_words() {
    for (name, word) in [
        ("tmp-2", "tmp"),
        ("tmp2", "tmp"),
        ("wip-1", "wip"),
        ("wip2", "wip"),
        ("test-3", "test"),
        ("test3", "test"),
        ("try-1", "try"),
        ("try1", "try"),
        ("new-2", "new"),
        ("new2", "new"),
        ("draft-4", "draft"),
        ("draft4", "draft"),
        ("temp-5", "temp"),
        ("temp5", "temp"),
        ("fix-wip-2", "wip"),
        ("feat/tmp-1", "tmp"),
    ] {
        let err = validate_branch_name(name, &[]).expect_err(name);
        assert!(
            err.reasons.contains(&BranchNameReason::GenericCounter {
                word: word.to_owned(),
            }),
            "{name}: {:?}",
            err.reasons
        );
    }
}

#[test]
fn test_rejects_trailing_counter_after_existing_branch() {
    let existing = ["main", "rate-limit-cache"];
    for (name, matched) in [
        ("rate-limit-cache-2", "rate-limit-cache"),
        ("rate-limit-cache2", "rate-limit-cache"),
        ("main-2", "main"),
        ("main2", "main"),
    ] {
        let err = validate_branch_name(name, &existing).expect_err(name);
        assert!(
            err.reasons
                .contains(&BranchNameReason::ExistingBranchCounter {
                    existing: matched.to_owned(),
                }),
            "{name}: {:?}",
            err.reasons
        );
    }
}

#[test]
fn test_rejects_underscores() {
    for name in ["rate_limit_cache", "fix-rate_limit"] {
        let err = validate_branch_name(name, &[]).expect_err(name);
        assert!(
            err.reasons.contains(&BranchNameReason::Underscore),
            "{name}: {:?}",
            err.reasons
        );
    }
}

#[test]
fn test_rejects_camel_case() {
    for name in [
        "rateLimit",
        "rateLimitCache",
        "RateLimitCacheEviction",
        "fix-rateLimit",
        "XMLParser-fix",
    ] {
        let err = validate_branch_name(name, &[]).expect_err(name);
        assert!(
            err.reasons.contains(&BranchNameReason::CamelCase),
            "{name}: {:?}",
            err.reasons
        );
    }
}

#[test]
fn test_rejects_fewer_than_two_words() {
    for name in ["fix", "wip", "refactor", "", "fix-", "-fix", "feat/fix"] {
        let err = validate_branch_name(name, &[]).expect_err(name);
        assert!(
            err.reasons.contains(&BranchNameReason::TooFewWords),
            "{name}: {:?}",
            err.reasons
        );
    }
}

#[test]
fn test_error_message_explains_reason_and_suggests_override() {
    let err = validate_branch_name("2026-04-fix", &[]).expect_err("invalid");
    let message = err.to_string();
    assert!(message.contains("2026-04-fix"), "{message}");
    assert!(message.contains("date prefix"), "{message}");
    assert!(message.contains("kebab-case"), "{message}");
    assert!(message.contains("--allow-name"), "{message}");
}
